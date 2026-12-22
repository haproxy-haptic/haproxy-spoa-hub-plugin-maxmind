use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::net::IpAddr;

use maxminddb::{LookupResult, MaxMindDbError, Reader};
use memmap2::{Mmap, MmapOptions};

use crate::config::{DatabaseEntry, Lookup, PluginConfig};
use crate::path::{AnyLeaf, Segment, compile_path, elements, path_display};
use crate::warn_log::WarnOnce;

/// The bytes of one database: mapped from its file, or read into memory.
pub enum DatabaseBytes {
    Mapped(Mmap),
    Owned(Vec<u8>),
}

impl AsRef<[u8]> for DatabaseBytes {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Mapped(map) => map,
            Self::Owned(bytes) => bytes,
        }
    }
}

impl DatabaseBytes {
    fn load(entry: &DatabaseEntry) -> std::io::Result<Self> {
        if !entry.mmap {
            return std::fs::read(&entry.path).map(Self::Owned);
        }
        let file = File::open(&entry.path)?;
        // SAFETY: a mapped file must never be modified in place (README, "Replacing
        // a database"). A new version arrives as a new file, or is renamed over the
        // old path, so the inode mapped here keeps its content until it is unmapped:
        // geoipupdate renames, and HAPTIC delivers each version to a new
        // content-addressed path (/var/lib/haptic/blobs/<sha256>) written to a
        // temporary file and renamed. Truncating or rewriting a mapped file would
        // fault (SIGBUS) or change records mid-lookup; `mmap = false` avoids that.
        // `populate` reads the file into the page cache now, so lookups start warm
        // instead of paying disk reads inside the SPOE call (README, "Memory").
        unsafe { MmapOptions::new().populate().map(&file) }.map(Self::Mapped)
    }
}

impl DatabaseBytes {
    /// Lock mapped pages in memory (mlock), so the kernel never drops them and
    /// a lookup never waits for the disk. Bytes read into memory are not locked.
    fn lock(&self) -> std::io::Result<bool> {
        match self {
            Self::Mapped(map) => map.lock().map(|()| true),
            Self::Owned(_) => Ok(false),
        }
    }
}

/// All MMDB readers opened at plugin init, keyed by operator alias.
pub struct LoadedDatabases {
    pub readers: BTreeMap<String, Reader<DatabaseBytes>>,
    mapped: BTreeSet<String>,
    locked: BTreeMap<String, usize>,
    /// Databases whose lock was refused, with the reason; they serve unlocked.
    pub lock_failures: Vec<(String, String)>,
}

impl LoadedDatabases {
    /// Open every configured database file exactly once.
    pub fn open(entries: &BTreeMap<String, DatabaseEntry>) -> Result<Self, String> {
        Self::open_with(entries, false)
    }

    /// [`open`](Self::open), locking the mapped databases in memory when `lock`
    /// is set. A refused lock leaves that database unlocked and serving.
    pub fn open_with(
        entries: &BTreeMap<String, DatabaseEntry>,
        lock: bool,
    ) -> Result<Self, String> {
        let mut readers = BTreeMap::new();
        let mut mapped = BTreeSet::new();
        let mut locked = BTreeMap::new();
        let mut lock_failures = Vec::new();
        for (alias, entry) in entries {
            let bytes = DatabaseBytes::load(entry);
            if let Ok(loaded) = &bytes {
                if matches!(loaded, DatabaseBytes::Mapped(_)) {
                    mapped.insert(alias.clone());
                }
                if lock {
                    match loaded.lock() {
                        Ok(true) => {
                            locked.insert(alias.clone(), loaded.as_ref().len());
                        }
                        Ok(false) => log::info!(
                            "database '{alias}' is read into memory (mmap = false), so lock_databases does not lock it"
                        ),
                        Err(e) => {
                            log::warn!(
                                "database '{alias}': locking its {} bytes in memory failed ({e}); it serves unlocked, so pages the kernel drops are read from disk again. Raise the process's RLIMIT_MEMLOCK or grant it CAP_IPC_LOCK.",
                                loaded.as_ref().len()
                            );
                            lock_failures.push((alias.clone(), e.to_string()));
                        }
                    }
                }
            }
            let reader = bytes
                .map_err(MaxMindDbError::from)
                .and_then(Reader::from_source)
                .map_err(|e| {
                    format!("failed to open database '{alias}' at '{}': {e}", entry.path)
                })?;
            readers.insert(alias.clone(), reader);
        }
        Ok(Self {
            readers,
            mapped,
            locked,
            lock_failures,
        })
    }

    /// Whether the database under `alias` is locked in memory; `None` if unknown.
    pub fn is_locked(&self, alias: &str) -> Option<bool> {
        self.readers
            .contains_key(alias)
            .then(|| self.locked.contains_key(alias))
    }

    /// Bytes locked in memory across all databases.
    pub fn locked_bytes(&self) -> usize {
        self.locked.values().sum()
    }

    /// Whether the database under `alias` is memory-mapped; `None` if unknown.
    pub fn is_mapped(&self, alias: &str) -> Option<bool> {
        self.readers
            .contains_key(alias)
            .then(|| self.mapped.contains(alias))
    }
}

/// A `Lookup` augmented with hot-path-friendly precomputed fields.
#[derive(Debug)]
pub struct CompiledLookup {
    pub name: String,
    pub database: String,
    pub input: String,
    pub path: Vec<String>,
    /// `path`, parsed once at load.
    pub segments: Vec<Segment>,
    pub path_display: String,
    pub output_var: String,
    pub status_var: String,
}

impl CompiledLookup {
    fn from_lookup(lookup: Lookup) -> Self {
        let path_display = path_display(&lookup.path);
        let status_var = format!("{}_status", lookup.output_var);
        let segments = compile_path(&lookup.path);
        Self {
            name: lookup.name,
            database: lookup.database,
            input: lookup.input,
            segments,
            path: lookup.path,
            path_display,
            output_var: lookup.output_var,
            status_var,
        }
    }
}

/// Routes incoming SPOE messages to the lookups bound to them. One message
/// name may map to multiple lookups (clarification Q2); the plugin executes all
/// of them and returns the union of their output variables.
pub struct LookupRouter {
    by_message: BTreeMap<String, Vec<usize>>,
    pub compiled: Vec<CompiledLookup>,
}

impl LookupRouter {
    pub fn from_lookups(lookups: Vec<Lookup>) -> Self {
        let mut by_message: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut compiled: Vec<CompiledLookup> = Vec::with_capacity(lookups.len());
        for (idx, lookup) in lookups.into_iter().enumerate() {
            by_message
                .entry(lookup.message.clone())
                .or_default()
                .push(idx);
            compiled.push(CompiledLookup::from_lookup(lookup));
        }
        Self {
            by_message,
            compiled,
        }
    }

    pub fn lookups_for(&self, message_name: &str) -> Option<&[usize]> {
        self.by_message.get(message_name).map(Vec::as_slice)
    }

    pub fn get(&self, idx: usize) -> &CompiledLookup {
        &self.compiled[idx]
    }
}

/// Outcome of executing a single lookup. Maps directly to the
/// `<output>_status` sibling variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupStatus {
    Ok,
    NotFound,
    Error,
}

impl LookupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NotFound => "not_found",
            Self::Error => "error",
        }
    }
}

/// The records one message's lookups read, so each database's tree is walked
/// once per address however many lookups read from it.
pub struct Records<'a> {
    databases: &'a LoadedDatabases,
    walked: Vec<(&'a str, IpAddr, Option<LookupResult<'a, DatabaseBytes>>)>,
}

impl<'a> Records<'a> {
    pub fn new(databases: &'a LoadedDatabases) -> Self {
        Self {
            databases,
            walked: Vec::new(),
        }
    }

    /// Tree walks so far: one per distinct database and address.
    pub fn walks(&self) -> usize {
        self.walked.len()
    }

    /// The record for `ip` in the lookup's database; `None` when the database
    /// could not be read, which the caller reports as `error`.
    fn record(
        &mut self,
        lookup: &CompiledLookup,
        ip: IpAddr,
    ) -> Option<&LookupResult<'a, DatabaseBytes>> {
        let position = self
            .walked
            .iter()
            .position(|(database, address, _)| *database == lookup.database && *address == ip);
        let position = match position {
            Some(position) => position,
            None => {
                let Some((alias, reader)) = self.databases.readers.get_key_value(&lookup.database)
                else {
                    // Validation guarantees this is unreachable, but bail safely if it
                    // ever isn't — surfacing as Error rather than panicking.
                    log::error!(
                        "lookup '{}' references unknown database alias '{}' at runtime",
                        lookup.name,
                        lookup.database
                    );
                    return None;
                };
                let result = reader
                    .lookup(ip)
                    .inspect_err(|e| log::warn!("lookup '{}' failed for {ip}: {e}", lookup.name))
                    .ok();
                self.walked.push((alias.as_str(), ip, result));
                self.walked.len() - 1
            }
        };
        self.walked[position].2.as_ref()
    }
}

/// Execute one compiled lookup against an IP and return the (value, status)
/// pair to emit as transaction variables.
///
/// On `LookupStatus::Ok` the value is the rendered leaf; otherwise the value
/// is the empty string. The status enum tells the caller whether to emit a
/// warning (NotFound for a missing field path, Error for a typo / non-leaf).
pub fn execute_lookup(
    lookup: &CompiledLookup,
    databases: &LoadedDatabases,
    ip: IpAddr,
    warn: &WarnOnce,
) -> (String, LookupStatus) {
    execute_lookup_in(&mut Records::new(databases), lookup, ip, warn)
}

/// [`execute_lookup`], reading the record from `records`.
pub fn execute_lookup_in(
    records: &mut Records<'_>,
    lookup: &CompiledLookup,
    ip: IpAddr,
    warn: &WarnOnce,
) -> (String, LookupStatus) {
    let Some(result) = records.record(lookup, ip) else {
        return (String::new(), LookupStatus::Error);
    };

    if !result.has_data() {
        // IP not in database — normal traffic, no warn-once entry.
        return (String::new(), LookupStatus::NotFound);
    }

    match result.decode_path::<AnyLeaf>(&elements(&lookup.segments)) {
        Ok(Some(leaf)) => (leaf.into_string(), LookupStatus::Ok),
        Ok(None) => {
            if warn.should_warn(&lookup.name, &lookup.path_display) {
                log::warn!(
                    "lookup '{}': MMDB field path '{}' missing for {ip}",
                    lookup.name,
                    lookup.path_display
                );
            }
            (String::new(), LookupStatus::NotFound)
        }
        Err(MaxMindDbError::Decoding { message, .. }) => {
            if warn.should_warn(&lookup.name, &lookup.path_display) {
                log::warn!(
                    "lookup '{}': MMDB path '{}' did not address a leaf value: {message}",
                    lookup.name,
                    lookup.path_display
                );
            }
            (String::new(), LookupStatus::Error)
        }
        Err(e) => {
            if warn.should_warn(&lookup.name, &lookup.path_display) {
                log::warn!(
                    "lookup '{}': MMDB error for {ip} at '{}': {e}",
                    lookup.name,
                    lookup.path_display
                );
            }
            (String::new(), LookupStatus::Error)
        }
    }
}

/// Build a `LookupRouter` and `LoadedDatabases` from a parsed `PluginConfig`.
/// Convenience wrapper used by the plugin entry point.
pub fn load(config: PluginConfig) -> Result<(LoadedDatabases, LookupRouter), String> {
    let databases = LoadedDatabases::open_with(&config.databases, config.lock_databases)?;
    let router = LookupRouter::from_lookups(config.lookups);

    // Log unreferenced database aliases so operators notice unused loads.
    for alias in databases.readers.keys() {
        if !router.compiled.iter().any(|l| l.database == *alias) {
            log::info!("database '{alias}' is configured but not referenced by any lookup");
        }
    }

    Ok((databases, router))
}
