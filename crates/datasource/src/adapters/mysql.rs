//! MySQL on the wire, through `mysql_async` on the same current-thread
//! runtime the Postgres transport uses, with rustls on ring. The
//! synchronous `mysql` crate was the first choice and its TLS feature
//! dragged in the old `webpki` and the unmaintained `rustls-pemfile`;
//! this crate's tree is ring and the bundle alone.
//!
//! MySQL's `--ssl-mode` is libpq's ladder under other names, and maps one
//! to one. The one difference from the other adapters: verification uses
//! the bundle the crate carries plus `ca_file`, not the platform's
//! store, because the crate takes certificate files and not a store.

use crate::rows::{Batcher, Capped, RowSink};
use crate::{Access, Connection, Error, Result, Rows, Secret, Sink, Source, SslMode};
use mysql_async::prelude::Queryable;

pub struct MySql {
    runtime: tokio::runtime::Runtime,
    conn: mysql_async::Conn,
    uid: String,
    warnings: Vec<String>,
    timeout: std::time::Duration,
    /// What it was opened from, to open it again: a read abandoned at
    /// the timeout leaves the connection mid-answer.
    again: (Connection, Option<Secret>),
    abandoned: bool,
    access: Access,
    /// A cancel asked of this connection, and how to reach the statement
    /// it runs from another: the server's options and this connection's
    /// id, for a `KILL QUERY` on a connection of its own.
    stop: crate::source::Stop,
    killable: std::sync::Arc<std::sync::Mutex<Option<(mysql_async::Opts, u32)>>>,
}

impl MySql {
    pub fn open(conn: &Connection, secret: Option<Secret>) -> Result<MySql> {
        let again = (conn.clone(), secret.clone());
        let host = conn.need(&conn.host, "host")?;
        let user = conn.need(&conn.username, "username")?;
        let password =
            secret.ok_or_else(|| Error::NoSecret { uid: conn.uid.clone(), env: crate::secret_env_var(&conn.uid, "password") })?;
        crate::tls::install_ring();

        let ssl = |mode: SslMode| -> Option<mysql_async::SslOpts> {
            let roots = conn.ca_file.as_ref().map(|p| vec![p.clone().into()]).unwrap_or_default();
            match mode {
                SslMode::Disable => None,
                SslMode::Prefer | SslMode::Require => Some(mysql_async::SslOpts::default().with_danger_accept_invalid_certs(true)),
                SslMode::VerifyCa => Some(mysql_async::SslOpts::default().with_root_certs(roots).with_danger_skip_domain_validation(true)),
                SslMode::VerifyFull => Some(mysql_async::SslOpts::default().with_root_certs(roots)),
            }
        };
        let opts = |ssl_opts: Option<mysql_async::SslOpts>| {
            mysql_async::OptsBuilder::default()
                .ip_or_hostname(host.clone())
                .tcp_port(conn.port.unwrap_or(3306))
                .user(Some(user.clone()))
                .pass(Some(password.expose().to_string()))
                .db_name(conn.database.clone())
                .ssl_opts(ssl_opts)
        };
        let plan: Vec<Option<mysql_async::SslOpts>> = match conn.sslmode {
            SslMode::Prefer => vec![ssl(SslMode::Prefer), None],
            other => vec![ssl(other)],
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::Connect(conn.uid.clone(), e.to_string()))?;
        let mut warnings = Vec::new();
        let mut last = String::new();
        let mut c = None;
        for (i, ssl_opts) in plan.into_iter().enumerate() {
            match runtime.block_on(mysql_async::Conn::new(opts(ssl_opts))) {
                Ok(conn_) => {
                    if i > 0 {
                        warnings.push(format!("{}: sslmode is prefer and TLS failed ({last}), so nothing is encrypted", conn.uid));
                    }
                    c = Some(conn_);
                    break;
                }
                Err(e) => last = crate::chain(&e),
            }
        }
        let mut c = c.ok_or_else(|| Error::Connect(conn.uid.clone(), last))?;
        // The statement timeout, enforced by the server; a SET is not user
        // SQL, so it does not pass through the guard.
        runtime
            .block_on(c.query_drop(format!("SET SESSION max_execution_time = {}", conn.timeout().as_millis())))
            .map_err(|e| Error::Connect(conn.uid.clone(), e.to_string()))?;
        Ok(MySql {
            stop: Default::default(),
            killable: Default::default(),
            runtime,
            conn: c,
            uid: conn.uid.clone(),
            warnings,
            timeout: conn.timeout(),
            again,
            abandoned: false,
            access: conn.access,
        })
    }
}

impl MySql {
    /// The statement's rows to `out` as the server sends them.
    fn read(&mut self, sql: &str, out: &mut dyn RowSink) -> Result<()> {
        self.access.check(sql)?;
        if self.abandoned {
            // Whole, runtime and all: a connection's sockets belong to
            // the runtime it was opened on.
            let (stop, killable) = (self.stop.clone(), self.killable.clone());
            *self = MySql::open(&self.again.0, self.again.1.clone())?;
            (self.stop, self.killable) = (stop, killable);
        }
        *self.killable.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((self.conn.opts().clone(), self.conn.id()));
        let stop = self.stop.clone();
        let uid = self.uid.clone();
        let fail = |e: mysql_async::Error| Error::Query(uid.clone(), crate::chain(&e));
        let (conn, timeout) = (&mut self.conn, self.timeout);
        let read = async {
            let mut result = conn.query_iter(sql).await.map_err(fail)?;
            let columns: Vec<String> = result.columns().map(|c| c.iter().map(|c| c.name_str().to_string()).collect()).unwrap_or_default();
            // Which columns are dates without a time: the value alone
            // cannot say, since a DATETIME at midnight looks the same.
            let dates: Vec<bool> = result
                .columns()
                .map(|c| c.iter().map(|c| c.column_type() == mysql_async::consts::ColumnType::MYSQL_TYPE_DATE).collect())
                .unwrap_or_default();
            let changed = result.affected_rows();
            let mut taken = out.columns(&columns);
            if columns.is_empty() && taken.is_ok() {
                taken = out.affected(changed);
            }
            while taken.is_ok() {
                let Some(row) = result.next().await.map_err(fail)? else { break };
                taken =
                    out.row(row.unwrap().into_iter().enumerate().map(|(i, v)| cell(v, dates.get(i).copied().unwrap_or(false))).collect());
            }
            if taken.is_err() {
                // Stopped early: the rows still on the wire are read past
                // here, so the connection is good for the next statement.
                let _ = result.drop_result().await;
            }
            taken
        };
        // The server times the statement; this times the whole read,
        // the rows' arrival included.
        let outcome = self.runtime.block_on(async {
            match futures_util::future::select(Box::pin(tokio::time::timeout(timeout, read)), Box::pin(asked(stop))).await {
                futures_util::future::Either::Left((done, _)) => Some(done),
                futures_util::future::Either::Right(_) => None,
            }
        });
        // A statement a cancel was asked of has not answered, even when
        // the server's KILL made it return early.
        let outcome = if self.stop.asked() { None } else { outcome };
        match outcome {
            None => {
                self.abandoned = true;
                Err(crate::source::Stop::error(&self.uid))
            }
            Some(Ok(done)) => done,
            Some(Err(_)) => {
                self.abandoned = true;
                Err(Error::Query(self.uid.clone(), format!("no answer within {}s; stopped (query_timeout)", timeout.as_secs())))
            }
        }
    }
}

impl Source for MySql {
    /// The server's own `KILL QUERY`, from a connection of its own; and
    /// the read here stops waiting.
    fn canceller(&self) -> Option<crate::Canceller> {
        let (stop, killable) = (self.stop.canceller(), self.killable.clone());
        Some(Box::new(move || {
            stop();
            let Some((opts, id)) = killable.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() else { return };
            let _ = std::thread::spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
                rt.block_on(async {
                    if let Ok(Ok(mut c)) = tokio::time::timeout(std::time::Duration::from_secs(10), mysql_async::Conn::new(opts)).await {
                        let _ = c.query_drop(format!("KILL QUERY {id}")).await;
                        let _ = c.disconnect().await;
                    }
                });
            });
        }))
    }

    fn set_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        use mysql_async::prelude::Queryable;
        let set = format!("SET SESSION max_execution_time = {}", timeout.as_millis());
        self.runtime.block_on(self.conn.query_drop(set)).map_err(|e| Error::Connect(self.uid.clone(), e.to_string()))?;
        self.timeout = timeout;
        Ok(())
    }

    fn query(&mut self, sql: &str, max_rows: usize) -> Result<Rows> {
        let mut kept = Capped::new(&self.uid, max_rows);
        self.read(sql, &mut kept)?;
        Ok(kept.finish())
    }

    fn stream(&mut self, sql: &str, sink: &mut dyn Sink) -> Result<()> {
        let mut batcher = Batcher::new(sink);
        self.read(sql, &mut batcher)?;
        batcher.finish()
    }

    fn adapter(&self) -> &str {
        "mysql"
    }

    fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// A MySQL value as text. Bytes are what strings and decimals arrive as;
/// `date_only` says the column is a DATE, so its value has no time to print.
fn cell(v: mysql_async::Value, date_only: bool) -> Option<String> {
    use mysql_async::Value::*;
    match v {
        NULL => None,
        Bytes(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        Int(n) => Some(n.to_string()),
        UInt(n) => Some(n.to_string()),
        Float(f) => Some(f.to_string()),
        Double(f) => Some(f.to_string()),
        Date(y, m, d, h, i, s, micro) => Some(if date_only {
            format!("{y:04}-{m:02}-{d:02}")
        } else if micro > 0 {
            format!("{y:04}-{m:02}-{d:02} {h:02}:{i:02}:{s:02}.{micro:06}")
        } else {
            format!("{y:04}-{m:02}-{d:02} {h:02}:{i:02}:{s:02}")
        }),
        Time(neg, days, h, i, s, _) => Some(format!("{}{:02}:{i:02}:{s:02}", if neg { "-" } else { "" }, u32::from(h) + days * 24)),
    }
}

/// Resolves once a cancel is asked: raced against a read, so a read
/// waiting on its server stops waiting.
async fn asked(stop: crate::source::Stop) {
    while !stop.asked() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}
