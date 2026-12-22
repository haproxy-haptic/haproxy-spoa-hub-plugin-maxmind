use std::collections::BTreeMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use maxmind_plugin::config::{DatabaseEntry, Lookup};
use maxmind_plugin::lookup::{
    CompiledLookup, LoadedDatabases, LookupRouter, LookupStatus, Records, execute_lookup,
    execute_lookup_in,
};
use maxmind_plugin::warn_log::WarnOnce;

const FIXTURES: &str = "tests/fixtures/MaxMind-DB/test-data";

fn fixture_path(name: &str) -> String {
    Path::new(FIXTURES)
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn databases(entries: &[(&str, &str)]) -> LoadedDatabases {
    open_paths(
        entries
            .iter()
            .map(|(alias, file)| (*alias, fixture_path(file), true)),
    )
}

fn open_paths<'a>(entries: impl IntoIterator<Item = (&'a str, String, bool)>) -> LoadedDatabases {
    let map: BTreeMap<String, DatabaseEntry> = entries
        .into_iter()
        .map(|(alias, path, mmap)| (alias.to_string(), DatabaseEntry { path, mmap }))
        .collect();
    LoadedDatabases::open(&map).unwrap_or_else(|e| panic!("failed to open databases: {e}"))
}

/// A fresh directory under the system temp dir, removed on drop.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("maxmind-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lookup(name: &str, db: &str, path: &[&str], output: &str) -> Lookup {
    Lookup {
        name: name.to_string(),
        message: "msg".to_string(),
        database: db.to_string(),
        input: "ip".to_string(),
        path: path.iter().map(|s| s.to_string()).collect(),
        output_var: output.to_string(),
    }
}

fn compile(l: Lookup) -> CompiledLookup {
    let router = LookupRouter::from_lookups(vec![l]);
    // Move the single compiled entry out — easier than re-implementing
    // CompiledLookup construction in the test crate.
    let mut compiled = router.compiled;
    compiled.remove(0)
}

fn warn() -> WarnOnce {
    WarnOnce::new(Duration::from_secs(60))
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

// --- T009: Field-path traversal against the bundled fixtures ---

#[test]
fn extract_country_iso_code_from_city_db_returns_value_and_ok_status() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    let l = compile(lookup(
        "country_code",
        "city",
        &["country", "iso_code"],
        "geo_country",
    ));
    let (value, status) = execute_lookup(&l, &dbs, ip("89.160.20.128"), &warn());
    assert_eq!(value, "SE");
    assert_eq!(status, LookupStatus::Ok);
}

#[test]
fn extract_missing_field_returns_empty_and_not_found_status() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    let l = compile(lookup("noexist", "city", &["nonexistent_key"], "out"));
    let (value, status) = execute_lookup(&l, &dbs, ip("89.160.20.128"), &warn());
    assert!(value.is_empty());
    assert_eq!(status, LookupStatus::NotFound);
}

#[test]
fn extract_non_leaf_field_returns_empty_and_error_status() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    // "country" is a map, not a leaf — decode_path::<AnyLeaf> must reject it.
    let l = compile(lookup("non_leaf", "city", &["country"], "out"));
    let (value, status) = execute_lookup(&l, &dbs, ip("89.160.20.128"), &warn());
    assert!(value.is_empty());
    assert_eq!(status, LookupStatus::Error);
}

// --- Array elements: a numeric segment indexes an array (#7) ---

#[test]
fn numeric_segment_indexes_the_subdivisions_array() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    // 2.125.160.216 -> subdivisions [ENG (England), WBK (West Berkshire)]
    let first = compile(lookup(
        "sub0",
        "city",
        &["subdivisions", "0", "iso_code"],
        "out",
    ));
    let (value, status) = execute_lookup(&first, &dbs, ip("2.125.160.216"), &warn());
    assert_eq!((value.as_str(), status), ("ENG", LookupStatus::Ok));

    let second = compile(lookup(
        "sub1",
        "city",
        &["subdivisions", "1", "names", "en"],
        "out",
    ));
    let (value, status) = execute_lookup(&second, &dbs, ip("2.125.160.216"), &warn());
    assert_eq!(
        (value.as_str(), status),
        ("West Berkshire", LookupStatus::Ok)
    );
}

#[test]
fn negative_segment_counts_from_the_end_of_the_array() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    let last = compile(lookup(
        "last",
        "city",
        &["subdivisions", "-1", "iso_code"],
        "out",
    ));
    let (value, status) = execute_lookup(&last, &dbs, ip("2.125.160.216"), &warn());
    assert_eq!((value.as_str(), status), ("WBK", LookupStatus::Ok));
    // one subdivision only: the last is also the first
    let (value, status) = execute_lookup(&last, &dbs, ip("81.2.69.142"), &warn());
    assert_eq!((value.as_str(), status), ("ENG", LookupStatus::Ok));
}

#[test]
fn index_past_the_end_returns_not_found() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    // 81.2.69.142 has a single subdivision
    let l = compile(lookup(
        "sub1",
        "city",
        &["subdivisions", "1", "iso_code"],
        "out",
    ));
    let (value, status) = execute_lookup(&l, &dbs, ip("81.2.69.142"), &warn());
    assert!(value.is_empty());
    assert_eq!(status, LookupStatus::NotFound);
}

#[test]
fn index_into_a_map_returns_error() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    // "country" is a map: an index does not fit its shape, like a key on a leaf
    let l = compile(lookup("bad", "city", &["country", "0"], "out"));
    let (value, status) = execute_lookup(&l, &dbs, ip("89.160.20.128"), &warn());
    assert!(value.is_empty());
    assert_eq!(status, LookupStatus::Error);
}

#[test]
fn extract_localized_name_via_path_returns_value() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    let l = compile(lookup(
        "country_de",
        "city",
        &["country", "names", "de"],
        "out",
    ));
    let (value, status) = execute_lookup(&l, &dbs, ip("89.160.20.128"), &warn());
    assert_eq!(value, "Schweden");
    assert_eq!(status, LookupStatus::Ok);
}

#[test]
fn extract_boolean_field_renders_true_or_false() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    // 89.160.20.128 → Sweden, in EU → is_in_european_union = true
    let l = compile(lookup(
        "in_eu",
        "city",
        &["country", "is_in_european_union"],
        "out",
    ));
    let (value, status) = execute_lookup(&l, &dbs, ip("89.160.20.128"), &warn());
    assert_eq!(value, "true");
    assert_eq!(status, LookupStatus::Ok);
}

#[test]
fn extract_numeric_field_renders_canonical_decimal() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    let l = compile(lookup("lat", "city", &["location", "latitude"], "out"));
    let (value, status) = execute_lookup(&l, &dbs, ip("89.160.20.128"), &warn());
    assert_eq!(status, LookupStatus::Ok);
    let parsed: f64 = value.parse().expect("latitude should be a parseable float");
    assert!(parsed.is_finite());
}

#[test]
fn extract_asn_number_returns_unsigned_integer_string() {
    let dbs = databases(&[("asn", "GeoLite2-ASN-Test.mmdb")]);
    let l = compile(lookup(
        "as_number",
        "asn",
        &["autonomous_system_number"],
        "out",
    ));
    let (value, status) = execute_lookup(&l, &dbs, ip("1.128.0.0"), &warn());
    assert_eq!(status, LookupStatus::Ok);
    let _: u64 = value
        .parse()
        .unwrap_or_else(|e| panic!("ASN should parse as u64: {e}, got '{value}'"));
}

#[test]
fn lookup_for_ip_not_in_database_returns_empty_and_not_found_status() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    let l = compile(lookup(
        "country_code",
        "city",
        &["country", "iso_code"],
        "out",
    ));
    let (value, status) = execute_lookup(&l, &dbs, ip("127.0.0.1"), &warn());
    assert!(value.is_empty());
    assert_eq!(status, LookupStatus::NotFound);
}

// --- T010: Multi-lookup against the same database loads the file once ---

#[test]
fn multi_lookup_against_same_database_loads_file_once() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    assert_eq!(dbs.readers.len(), 1);

    // Build a router with two lookups against the same alias and verify the
    // database map is still single-entry (the router does not reopen files).
    let lookups = vec![
        lookup("a", "city", &["country", "iso_code"], "out_a"),
        lookup("b", "city", &["city", "names", "en"], "out_b"),
    ];
    let router = LookupRouter::from_lookups(lookups);
    assert_eq!(router.compiled.len(), 2);
    assert_eq!(dbs.readers.len(), 1);
}

#[test]
fn ipv6_lookup_returns_record() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    let l = compile(lookup(
        "country_code",
        "city",
        &["country", "iso_code"],
        "out",
    ));
    let (value, status) = execute_lookup(&l, &dbs, ip("2001:218::"), &warn());
    assert_eq!(value, "JP");
    assert_eq!(status, LookupStatus::Ok);
}

// --- Memory-mapped databases ---

#[test]
fn databases_are_memory_mapped_by_default() {
    let dbs = databases(&[("city", "GeoIP2-City-Test.mmdb")]);
    assert_eq!(dbs.is_mapped("city"), Some(true));
    assert_eq!(dbs.is_mapped("unknown"), None);
}

#[test]
fn mmap_false_reads_the_database_into_memory() {
    let dbs = open_paths([("city", fixture_path("GeoIP2-City-Test.mmdb"), false)]);
    assert_eq!(dbs.is_mapped("city"), Some(false));
    let l = compile(lookup("cc", "city", &["country", "iso_code"], "out"));
    let (value, status) = execute_lookup(&l, &dbs, ip("2001:218::"), &warn());
    assert_eq!((value.as_str(), status), ("JP", LookupStatus::Ok));
}

#[test]
fn mapped_database_keeps_serving_after_its_path_is_replaced_and_removed() {
    let scratch = ScratchDir::new("replace");
    let db_path = scratch.0.join("db.mmdb");
    fs::copy(fixture_path("GeoIP2-City-Test.mmdb"), &db_path).unwrap();
    let dbs = open_paths([("city", db_path.to_string_lossy().into_owned(), true)]);

    // How updaters replace a database: write a new file, rename it over the
    // old name, later unlink it. The mapped inode keeps its content.
    let next = scratch.0.join("db.mmdb.tmp");
    fs::copy(fixture_path("GeoIP2-Country-Test.mmdb"), &next).unwrap();
    fs::rename(&next, &db_path).unwrap();
    fs::remove_file(&db_path).unwrap();

    let l = compile(lookup("city_name", "city", &["city", "names", "en"], "out"));
    let (value, status) = execute_lookup(&l, &dbs, ip("2.125.160.216"), &warn());
    assert_eq!((value.as_str(), status), ("Boxford", LookupStatus::Ok));
}

#[test]
fn opening_a_missing_database_names_alias_and_path() {
    let map = BTreeMap::from([(
        "city".to_string(),
        DatabaseEntry {
            path: "/nonexistent/db.mmdb".to_string(),
            mmap: true,
        },
    )]);
    let err = LoadedDatabases::open(&map).err().expect("open must fail");
    assert!(
        err.contains("'city'") && err.contains("/nonexistent/db.mmdb"),
        "{err}"
    );
}

// --- One tree walk per database and address ---

#[test]
fn lookups_sharing_a_database_walk_its_tree_once() {
    let dbs = databases(&[
        ("city", "GeoIP2-City-Test.mmdb"),
        ("asn", "GeoLite2-ASN-Test.mmdb"),
    ]);
    let lookups: Vec<CompiledLookup> = LookupRouter::from_lookups(vec![
        lookup("a", "city", &["country", "iso_code"], "o1"),
        lookup("b", "asn", &["autonomous_system_number"], "o2"),
        lookup("c", "city", &["city", "names", "en"], "o3"),
        lookup("d", "city", &["subdivisions", "0", "iso_code"], "o4"),
    ])
    .compiled;
    let address = ip("89.160.20.128");
    let mut records = Records::new(&dbs);
    for l in &lookups {
        let shared = execute_lookup_in(&mut records, l, address, &warn());
        assert_eq!(
            shared,
            execute_lookup(l, &dbs, address, &warn()),
            "{}",
            l.name
        );
    }
    assert_eq!(records.walks(), 2);

    // Another address is another walk, also for a database already walked.
    execute_lookup_in(&mut records, &lookups[0], ip("2001:218::"), &warn());
    assert_eq!(records.walks(), 3);
}
