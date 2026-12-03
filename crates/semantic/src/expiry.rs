//! How long a dimension's sample is good for: `sample_expiry`, on a
//! field or on a datasource's entry, or on one request to read or make a
//! sample.
//!
//! Written as a name, `hourly`, `daily`, `weekly`, `monthly`,
//! `quarterly`, `yearly` or `never`, or as a count of one of them:
//! `6h`, `3d`, `2w`, `3mo`, `2q`, `1y`. Months are `mo`: a bare `m` is
//! minutes in `cache_ttl` and months in a relative date, so here it is
//! neither, and refused. Nothing is finer than an hour.
//!
//! An expiry is a length of time from when the sample was read, never a
//! boundary on the calendar: hours, days and weeks are fixed lengths,
//! and months, quarters and years move the date by calendar months and
//! keep the day where the month has it (January 31 and a month is the
//! last day of February). All of it in UTC.

/// What a count is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryUnit {
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

/// How long a sample is good for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleExpiry {
    /// This many of a unit after it was read.
    Every(u32, ExpiryUnit),
    /// Until it is made again by request, or invalidated.
    Never,
}

impl SampleExpiry {
    /// What a sample is good for when neither its field nor its
    /// datasource says.
    pub const DEFAULT: SampleExpiry = SampleExpiry::Every(1, ExpiryUnit::Week);

    /// Reads one as it is written; the error says what was wrong with it.
    pub fn parse(text: &str) -> Result<SampleExpiry, String> {
        let t = text.trim().to_lowercase();
        let wrong = || {
            format!(
                "sample_expiry {text:?} is not an expiry: write hourly, daily, weekly, monthly, quarterly, yearly or never, or a count such as 6h, 3d, 2w, 3mo, 2q, 1y"
            )
        };
        let named = match t.as_str() {
            "never" => return Ok(SampleExpiry::Never),
            "hourly" => Some(ExpiryUnit::Hour),
            "daily" => Some(ExpiryUnit::Day),
            "weekly" => Some(ExpiryUnit::Week),
            "monthly" => Some(ExpiryUnit::Month),
            "quarterly" => Some(ExpiryUnit::Quarter),
            "yearly" => Some(ExpiryUnit::Year),
            _ => None,
        };
        if let Some(unit) = named {
            return Ok(SampleExpiry::Every(1, unit));
        }
        let digits = t.bytes().take_while(u8::is_ascii_digit).count();
        let (count, unit) = t.split_at(digits);
        let unit = match unit {
            "h" => ExpiryUnit::Hour,
            "d" => ExpiryUnit::Day,
            "w" => ExpiryUnit::Week,
            "mo" => ExpiryUnit::Month,
            "q" => ExpiryUnit::Quarter,
            "y" => ExpiryUnit::Year,
            "m" => {
                return Err(format!(
                    "sample_expiry {text:?}: m is minutes in cache_ttl and months in a relative date, so it is not taken here; write {count}mo for months, and nothing is finer than an hour"
                ))
            }
            _ => return Err(wrong()),
        };
        match count.parse::<u32>() {
            Ok(n) if n > 0 => Ok(SampleExpiry::Every(n, unit)),
            _ => Err(wrong()),
        }
    }

    /// When a sample read at `sampled_at` stops being fresh, in seconds
    /// since the epoch; `None` for one that never does.
    pub fn expires_at(self, sampled_at: i64) -> Option<i64> {
        let (n, unit) = match self {
            SampleExpiry::Never => return None,
            SampleExpiry::Every(n, unit) => (i64::from(n), unit),
        };
        Some(match unit {
            ExpiryUnit::Hour => sampled_at.saturating_add(n * 3600),
            ExpiryUnit::Day => sampled_at.saturating_add(n * 86_400),
            ExpiryUnit::Week => sampled_at.saturating_add(n * 7 * 86_400),
            ExpiryUnit::Month => add_months(sampled_at, n),
            ExpiryUnit::Quarter => add_months(sampled_at, n * 3),
            ExpiryUnit::Year => add_months(sampled_at, n * 12),
        })
    }

    /// Whether a sample read at `sampled_at` is past its expiry at `now`.
    pub fn expired(self, sampled_at: i64, now: i64) -> bool {
        self.expires_at(sampled_at).is_some_and(|at| now > at)
    }
}

impl std::fmt::Display for SampleExpiry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (n, unit) = match self {
            SampleExpiry::Never => return f.write_str("never"),
            SampleExpiry::Every(n, unit) => (*n, *unit),
        };
        if n == 1 {
            return f.write_str(match unit {
                ExpiryUnit::Hour => "hourly",
                ExpiryUnit::Day => "daily",
                ExpiryUnit::Week => "weekly",
                ExpiryUnit::Month => "monthly",
                ExpiryUnit::Quarter => "quarterly",
                ExpiryUnit::Year => "yearly",
            });
        }
        let unit = match unit {
            ExpiryUnit::Hour => "h",
            ExpiryUnit::Day => "d",
            ExpiryUnit::Week => "w",
            ExpiryUnit::Month => "mo",
            ExpiryUnit::Quarter => "q",
            ExpiryUnit::Year => "y",
        };
        write!(f, "{n}{unit}")
    }
}

/// Days since the epoch of a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a count of days since the epoch.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// A time moved on by whole calendar months, the day kept where the
/// month has it and the time of day as it was.
fn add_months(secs: i64, months: i64) -> i64 {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + months;
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    days_from_civil(y, m, d.min(days_in(y, m))) * 86_400 + rem
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i64, m: i64, d: i64, h: i64) -> i64 {
        days_from_civil(y, m, d) * 86_400 + h * 3600
    }

    #[test]
    fn every_name_and_unit_reads() {
        use ExpiryUnit::*;
        let every = |n, u| Ok(SampleExpiry::Every(n, u));
        assert_eq!(SampleExpiry::parse("hourly"), every(1, Hour));
        assert_eq!(SampleExpiry::parse("daily"), every(1, Day));
        assert_eq!(SampleExpiry::parse("Weekly"), every(1, Week));
        assert_eq!(SampleExpiry::parse("monthly"), every(1, Month));
        assert_eq!(SampleExpiry::parse("quarterly"), every(1, Quarter));
        assert_eq!(SampleExpiry::parse("yearly"), every(1, Year));
        assert_eq!(SampleExpiry::parse("never"), Ok(SampleExpiry::Never));
        assert_eq!(SampleExpiry::parse("6h"), every(6, Hour));
        assert_eq!(SampleExpiry::parse(" 3d "), every(3, Day));
        assert_eq!(SampleExpiry::parse("2w"), every(2, Week));
        assert_eq!(SampleExpiry::parse("3mo"), every(3, Month));
        assert_eq!(SampleExpiry::parse("2q"), every(2, Quarter));
        assert_eq!(SampleExpiry::parse("1y"), every(1, Year));
    }

    #[test]
    fn a_bare_m_and_anything_finer_than_an_hour_are_refused() {
        let e = SampleExpiry::parse("30m").unwrap_err();
        assert!(e.contains("30mo") && e.contains("minutes"), "{e}");
        for bad in ["", "0", "0d", "10s", "w", "2 w", "-1", "1.5d", "fortnightly", "2x"] {
            assert!(SampleExpiry::parse(bad).is_err(), "{bad:?} should not read");
        }
    }

    #[test]
    fn it_is_written_as_it_reads() {
        for text in ["hourly", "daily", "weekly", "monthly", "quarterly", "yearly", "never", "6h", "3d", "2w", "3mo", "2q", "5y"] {
            assert_eq!(SampleExpiry::parse(text).unwrap().to_string(), text);
        }
    }

    #[test]
    fn fixed_lengths_are_fixed_and_months_follow_the_calendar() {
        let t = at(2026, 12, 3, 10);
        assert_eq!(SampleExpiry::parse("6h").unwrap().expires_at(t), Some(t + 6 * 3600));
        assert_eq!(SampleExpiry::parse("weekly").unwrap().expires_at(t), Some(t + 7 * 86_400));
        assert_eq!(SampleExpiry::parse("monthly").unwrap().expires_at(t), Some(at(2027, 1, 3, 10)));
        assert_eq!(SampleExpiry::parse("quarterly").unwrap().expires_at(t), Some(at(2027, 3, 3, 10)));
        assert_eq!(SampleExpiry::parse("yearly").unwrap().expires_at(t), Some(at(2027, 12, 3, 10)));
        assert_eq!(SampleExpiry::Never.expires_at(t), None);
    }

    #[test]
    fn a_day_the_month_lacks_is_its_last() {
        let monthly = SampleExpiry::parse("monthly").unwrap();
        assert_eq!(monthly.expires_at(at(2026, 1, 31, 8)), Some(at(2026, 2, 28, 8)));
        assert_eq!(monthly.expires_at(at(2028, 1, 31, 8)), Some(at(2028, 2, 29, 8)), "a leap year");
        assert_eq!(SampleExpiry::parse("yearly").unwrap().expires_at(at(2028, 2, 29, 0)), Some(at(2029, 2, 28, 0)));
    }

    #[test]
    fn expired_is_past_the_moment_not_at_it() {
        let daily = SampleExpiry::parse("daily").unwrap();
        assert!(!daily.expired(0, 86_400));
        assert!(daily.expired(0, 86_401));
        assert!(!SampleExpiry::Never.expired(0, i64::MAX));
    }
}
