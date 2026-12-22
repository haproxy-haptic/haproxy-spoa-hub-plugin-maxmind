//! `lock_databases`, in a process of its own: the refused-lock case lowers this
//! process's RLIMIT_MEMLOCK.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use maxmind_plugin::config::{DatabaseEntry, Lookup};
use maxmind_plugin::lookup::{LoadedDatabases, LookupRouter, LookupStatus, execute_lookup};
use maxmind_plugin::warn_log::WarnOnce;

const CITY: &str = "tests/fixtures/MaxMind-DB/test-data/GeoIP2-City-Test.mmdb";

fn entries(mmap: bool) -> BTreeMap<String, DatabaseEntry> {
    BTreeMap::from([(
        "city".to_string(),
        DatabaseEntry {
            path: CITY.to_string(),
            mmap,
        },
    )])
}

fn country(dbs: &LoadedDatabases) -> (String, LookupStatus) {
    let router = LookupRouter::from_lookups(vec![Lookup {
        name: "country".into(),
        message: "m".into(),
        database: "city".into(),
        input: "ip".into(),
        path: vec!["country".into(), "iso_code".into()],
        output_var: "out".into(),
    }]);
    let ip: IpAddr = "2001:218::".parse().unwrap();
    execute_lookup(
        router.get(0),
        dbs,
        ip,
        &WarnOnce::new(Duration::from_secs(60)),
    )
}

fn set_memlock_limit(bytes: u64) {
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    // SAFETY: setrlimit reads the struct it is given and nothing else.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &limit) }, 0);
}

fn memlock_limit() -> u64 {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only the struct it is given.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) },
        0
    );
    limit.rlim_cur
}

fn may_lock_beyond_the_limit() -> bool {
    // CAP_IPC_LOCK ignores RLIMIT_MEMLOCK; as root, assume it is held.
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn lock_databases_locks_mapped_pages_or_serves_unlocked() {
    let file_size = std::fs::metadata(CITY).unwrap().len() as usize;

    let unlocked = LoadedDatabases::open(&entries(true)).unwrap();
    assert_eq!(unlocked.is_locked("city"), Some(false));
    assert_eq!(unlocked.locked_bytes(), 0);

    let read = LoadedDatabases::open_with(&entries(false), true).unwrap();
    assert_eq!(
        read.is_locked("city"),
        Some(false),
        "mmap = false is never locked"
    );
    assert!(read.lock_failures.is_empty());

    if may_lock_beyond_the_limit() || memlock_limit() >= 2 * file_size as u64 {
        let locked = LoadedDatabases::open_with(&entries(true), true).unwrap();
        assert_eq!(locked.is_locked("city"), Some(true));
        assert_eq!(locked.locked_bytes(), file_size);
        assert!(locked.lock_failures.is_empty());
        assert_eq!(country(&locked), ("JP".to_string(), LookupStatus::Ok));
    }
    if may_lock_beyond_the_limit() {
        return;
    }

    // Without CAP_IPC_LOCK, a zero RLIMIT_MEMLOCK refuses every lock: the
    // database serves unlocked and the failure is reported.
    set_memlock_limit(0);
    let refused = LoadedDatabases::open_with(&entries(true), true).unwrap();
    assert_eq!(refused.is_locked("city"), Some(false));
    assert_eq!(refused.locked_bytes(), 0);
    assert_eq!(refused.lock_failures.len(), 1);
    assert_eq!(refused.lock_failures[0].0, "city");
    assert_eq!(country(&refused), ("JP".to_string(), LookupStatus::Ok));
}
