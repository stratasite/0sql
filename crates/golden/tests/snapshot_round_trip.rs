//! A snapshot written back is the snapshot read: an optional key a
//! build adds (`sample_expiry` on a field) must not appear in, or move
//! anything of, a snapshot that never set it.

use std::io::Read;
use zsql_golden::Fixtures;
use zsql_semantic::Snapshot;

#[test]
fn every_fixture_snapshot_writes_back_as_it_was_read() {
    let fixtures = Fixtures::open(Fixtures::default_root());
    let hashes = fixtures.snapshot_hashes().expect("snapshots");
    assert!(!hashes.is_empty());
    for hash in hashes {
        let path = fixtures.root().join("universes").join(format!("{hash}.json.gz"));
        let mut text = String::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&path).expect("a snapshot")).read_to_string(&mut text).expect("gzip");
        let read = Snapshot::from_str(&text).expect("it loads");
        let written = serde_json::to_string(&read).expect("it writes");
        assert!(!written.contains("sample_expiry"), "{hash}: an expiry nobody set was written");
        // What was written reads back to the same bytes.
        let again = serde_json::to_string(&Snapshot::from_str(&written).expect("it loads again")).expect("it writes again");
        assert_eq!(written, again, "{hash}: a second round trip moved bytes");
    }
}
