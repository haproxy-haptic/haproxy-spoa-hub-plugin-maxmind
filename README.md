# HAProxy SPOA Hub — MaxMind Plugin

A [haproxy-spoa-hub](https://github.com/haproxy-haptic/haproxy-spoa-hub) plugin that performs MaxMind GeoIP lookups. Supports every MaxMind MMDB database type — City, Country, ASN, Anonymous IP, ISP, Connection Type, Domain — by addressing arbitrary field paths inside the record.

## Overview

The plugin memory-maps MaxMind MMDB files at startup and exposes their records as transaction-scoped HAProxy variables. Operators define **named lookups**, each binding one HAProxy SPOE message to one field path inside one database, producing one transaction variable plus a sibling status variable. This brings the flexibility of [HAProxy Enterprise's MaxMind module](https://www.haproxy.com/documentation/haproxy-enterprise/enterprise-modules/geolocation/maxmind/) and its `maxmind-lookup` converter to HAProxy Community Edition.

Databases are mapped once at init and read into the page cache before the plugin serves, so there is no per-request disk I/O while the page cache holds them. A single lookup completes in single-digit microseconds. See [Memory](#memory) for what that costs and what happens when memory runs short.

## Quick Start

### Prerequisites

- [haproxy-spoa-hub](https://github.com/haproxy-haptic/haproxy-spoa-hub) built and running
- One or more MaxMind MMDB database files (e.g., [GeoLite2-City](https://dev.maxmind.com/geoip/geolite2-free-geolocation-data))
- Rust toolchain (>= 1.86) for building the plugin

### Build

```bash
cargo build --release
```

The output is `target/release/libmaxmind_plugin.so`. Copy it to the hub's plugin directory.

### Configure the Hub

```toml
[[plugins]]
name     = "maxmind"
library  = "libmaxmind_plugin.so"
messages = ["geoip-enrich"]

[plugins.params]
cache_size = 100000                  # optional LRU of lookup results; 0 (default) disables it

# Load every MMDB file under an operator-chosen alias.
[plugins.params.databases]
city = { path = "/data/GeoLite2-City.mmdb" }
asn  = { path = "/data/GeoLite2-ASN.mmdb"  }

# Define exactly the extractions you want. Multiple lookups MAY share a
# message name; the plugin runs all of them in one round-trip and returns
# the union of their output variables.
[[plugins.params.lookups]]
name       = "country_code"
message    = "geoip-enrich"
database   = "city"
path       = ["country", "iso_code"]
output_var = "geo_country"

[[plugins.params.lookups]]
name       = "as_number"
message    = "geoip-enrich"
database   = "asn"
path       = ["autonomous_system_number"]
output_var = "geo_asn"

[[plugins.params.lookups]]
name       = "forwarded_country"
message    = "geoip-enrich"
database   = "city"
input      = "client_ip"           # override; defaults to "input" when omitted
path       = ["country", "iso_code"]
output_var = "geo_fwd_country"
```

### Configure HAProxy

#### SPOE agent definition (`spoe-maxmind.conf`)

```
[maxmind]
spoe-agent maxmind-agent
    messages    geoip-enrich
    option var-prefix maxmind
    option continue-on-error
    timeout hello      2s
    timeout idle       5m
    timeout processing 10ms
    use-backend spoa-hub-backend

spoe-message geoip-enrich
    args input=src client_ip=req.hdr(X-Forwarded-For)
    event on-frontend-http-request
```

Each lookup's `input` field names the SPOE argument it reads (default `input`); the HAProxy `args` line binds each argument name to a sample expression with `args <name>=<sample-expression>`. The names on both sides must match — in the example above, `country_code` and `as_number` read the `input` argument bound to `src`, while `forwarded_country` reads the `client_ip` argument bound to `req.hdr(X-Forwarded-For)`. Any HAProxy sample expression works on the right side of the binding (`src`, `req.hdr(...)`, `var(...)`, `src,ipmask(24)`, etc.).

#### HAProxy frontend (`haproxy.cfg`)

```haproxy
frontend www
    bind *:80
    filter spoe engine maxmind config /etc/haproxy/spoe-maxmind.conf

    http-request set-header X-Country %[var(txn.maxmind.geo_country)]
    http-request set-header X-ASN     %[var(txn.maxmind.geo_asn)]

    # Branch on the status variable to distinguish "not in DB" from "ok".
    use_backend eu-servers \
        if { var(txn.maxmind.geo_country_status) -m str ok } \
           { var(txn.maxmind.geo_country) -m str -f /etc/haproxy/eu-iso-codes.lst }

    default_backend app

backend spoa-hub-backend
    mode spop
    server hub /var/run/spoe/hub.sock
```

### Verify

```bash
curl -v http://localhost:80/ 2>&1 | grep -E 'X-(Country|ASN)'
```

## Configuration Reference

### Top-level

| Parameter | Type | Description |
|---|---|---|
| `databases` | table of tables | Operator-chosen alias → `{ path = "...", mmap = true }`. Required, must contain at least one entry. |
| `lookups` | array of tables | Named extractions. Required, must contain at least one entry. |
| `cache_size` | integer | Lookup results the LRU cache holds, one per lookup and input address. `0` (default) disables the cache. See [Lookup cache](#lookup-cache). |
| `lock_databases` | boolean | Lock the mapped databases in memory, so lookups never read from disk. `false` (default) leaves their pages reclaimable. See [Locking databases in memory](#locking-databases-in-memory). |

### Per-database

| Field | Type | Default | Description |
|---|---|---|---|
| `path` | string | *(required)* | MMDB file to load. |
| `mmap` | boolean | `true` | Memory-map the file. `false` reads it into the plugin's memory instead; use it only when the file may be rewritten in place (see [Replacing a database](#replacing-a-database)). |

### Per-lookup

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | string | *(required)* | Internal identifier. Must be unique across all lookups. Used in log messages and warning deduplication keys. |
| `message` | string | *(required)* | SPOE message name this lookup answers to. Multiple lookups may share a message name. |
| `database` | string | *(required)* | Alias of a database loaded under `[plugins.params.databases]`. |
| `input` | string | `"input"` | Name of the SPOE message argument carrying the lookup value. Match this in the HAProxy `spoe-message` definition (e.g. `args input=src` or `args client_ip=req.hdr(X-Forwarded-For)`). |
| `path` | array of strings | *(required)* | Ordered list of map keys traversing the MMDB record to a leaf value. |
| `output_var` | string | *(required)* | Transaction-scope variable receiving the leaf value. The plugin also emits `<output_var>_status` carrying `ok`, `not_found`, or `error`. |

### How field paths work

A field path is an ordered list of map keys and array indexes, just like the path arguments to the HAProxy Enterprise `maxmind-lookup` converter. A segment of decimal digits indexes an array (`"0"` is the first element) and `-` followed by digits counts from the end (`"-1"` is the last); every other segment is a map key. To find valid paths, consult the MaxMind MMDB schema for your database — for example by running `mmdblookup` against your file and reading the JSON output. Common paths:

| Path | Database | Leaf type | Example value |
|---|---|---|---|
| `["country", "iso_code"]` | City / Country | string | `SE` |
| `["country", "names", "de"]` | City / Country | string | `Schweden` |
| `["country", "is_in_european_union"]` | City / Country | bool | `true` |
| `["city", "names", "en"]` | City | string | `Stockholm` |
| `["subdivisions", "0", "iso_code"]` | City | string | `AB` (first subdivision) |
| `["subdivisions", "-1", "names", "en"]` | City | string | most specific subdivision's name |
| `["location", "latitude"]` | City | float | `59.3293` |
| `["location", "time_zone"]` | City | string | `Europe/Stockholm` |
| `["postal", "code"]` | City | string | `11122` |
| `["autonomous_system_number"]` | ASN / ISP | int | `29518` |
| `["autonomous_system_organization"]` | ASN / ISP | string | `Bredband2 AB` |
| `["isp"]` | ISP | string | `Comhem` |
| `["is_tor_exit_node"]` | Anonymous IP | bool | `true` |
| `["connection_type"]` | Connection Type | string | `Cable/DSL` |
| `["domain"]` | Domain | string | `example.com` |

Strings render verbatim, integers and floats use their canonical decimal form, and booleans become the literal `"true"` or `"false"`. Missing keys, indexes past the end of an array and addresses-not-in-database yield an empty string with status `not_found`. A path that lands on a non-leaf node (map or array), or indexes a map, yields an empty string with status `error` and a one-time warning naming the offending lookup.

### Status variable

For every lookup the plugin emits a sibling `<output_var>_status` variable carrying one of:

| Value | Meaning |
|---|---|
| `ok` | Leaf value extracted successfully — the primary variable carries it. |
| `not_found` | Either the IP is not present in the database, or the configured field path does not exist in the matching record. The primary variable is empty. |
| `error` | The input value was not a valid IP, or the field path landed on a non-leaf node (operator typo). The primary variable is empty. |

Operators who don't need this signal can ignore it; operators who do can branch on it from HAProxy ACLs without parsing the primary value.

### Error behavior

- **Plugin receives a message name with no lookups bound**: Returns a hub-level error.
- **Lookup's declared `input` argument is missing from the message**: Returns a hub-level error naming both the lookup and the missing argument — this is a configuration mismatch between HAProxy and the hub.
- **Invalid configuration at startup** (unknown database alias, duplicate output variable, duplicate lookup name, missing required field, legacy 0.1.0 keys): Plugin fails to initialize with a descriptive error.
- **Per-request data anomalies** (IP not in DB, malformed input value, missing field path, non-leaf path): Sets the output variable to empty, sets the status variable accordingly, and emits a warning at most once per `(lookup_name, path)` per dedup window. The SPOE transaction is never aborted by data anomalies.

## Memory

A mapped database lives in the kernel's page cache, not in the plugin's own memory. The plugin reads each file into the page cache when it loads (`MAP_POPULATE`), so it starts serving with every page resident and its lookups match the in-memory reader's latency. Unlike a copy in the plugin's memory, those pages are reclaimable: under memory pressure, including a container's memory limit, the kernel drops the pages lookups have not touched recently instead of killing the process, and the hot part stays. A lookup that lands on a dropped page reads it from disk inside the SPOE call, which takes milliseconds rather than microseconds (see [Performance](#performance)). Size the memory so the part of the databases your traffic touches stays cached.

When the hub reloads the plugin for a new database version, the new instance maps the new file while the old one still serves. The old version's pages are reclaimable too, and are freed when the old instance is dropped, so a reload no longer needs room for two private copies.

With `mmap = false` the plugin reads each file into its own memory: the whole file counts against the process, and a reload briefly holds both versions.

### Locking databases in memory

`lock_databases = true` locks every mapped database in memory (`mlock`) after loading it, as HAProxy Enterprise's `mlock_max` does for its module. The kernel then never drops a database page, so no lookup waits for the disk, but the whole files count against the process's memory as if they were read into it, and a memory limit below them gets the process killed instead of the pages dropped.

Locking needs permission. Without `CAP_IPC_LOCK`, a process may lock at most its `RLIMIT_MEMLOCK` (often 8 MiB); raise that limit to cover the databases, twice over if they change while the hub runs: when the hub reloads the plugin for a new version, the new instance locks the new file while the old instance still holds the old one. In a container the limit usually comes from the container runtime, not from the container spec. A database whose lock is refused keeps serving unlocked, and the plugin logs a warning naming the database and the reason. Databases read into memory (`mmap = false`) are never locked.

| metric | kind | labels |
|---|---|---|
| `locked_bytes` | gauge | _(no labels)_ |
| `lock_failures_total` | counter | `database` |

### Replacing a database

Never modify a mapped file in place. Deliver a new version as a new file and point the plugin at it, or write it to a temporary file and rename it over the old path, as `geoipupdate` does. The instance that mapped the old file keeps reading the old content until it is dropped. Truncating or rewriting a mapped file (`cp new.mmdb db.mmdb`, `>`) makes lookups read partial data or crash the hub with `SIGBUS`. If your update process rewrites files in place, set `mmap = false` for them.

The plugin does not watch its files. A new version takes effect when the hub reloads the plugin, for example because its params name a new path.

### Database age

Two gauges per configured database tell you how old the data it serves is, and whether a new version has arrived:

| metric | kind | labels |
|---|---|---|
| `database_build_timestamp_seconds` | gauge | `database` |
| `database_loaded_timestamp_seconds` | gauge | `database` |

`database_build_timestamp_seconds` is the database's `build_epoch` metadata field: when the vendor built the file, in seconds since the Unix epoch. `database_loaded_timestamp_seconds` is when the serving plugin instance loaded it. `database` is the alias from `[plugins.params.databases]`. Both appear under the hub's `plugin_maxmind_` prefix, so the age of the data is `time() - plugin_maxmind_database_build_timestamp_seconds` in PromQL, and the time since the last reload is `time() - plugin_maxmind_database_loaded_timestamp_seconds`.

Each instance sets both at init, and the serving instance sets them again at most every 10 seconds while it handles messages, so they describe the instance that serves even when a reload ends up keeping the previous one. The hub cannot remove a series: a database you remove from the configuration keeps its last values until the hub restarts.

### Lookup cache

`cache_size` enables an LRU cache of lookup results, like the `maxmind-cache-size` setting of HAProxy Enterprise's MaxMind module. It holds one entry per lookup and input address and answers a repeated lookup without reading the database, in about 0.3 µs. It helps most when a few clients make most requests, and it keeps their results available when the kernel has dropped the pages they live on.

Each entry takes about 170 bytes for a value of up to 24 bytes, plus the length of a longer value, so `cache_size = 100000` takes about 17 MiB. The cache belongs to one plugin instance: a reload, which every new database version is, starts with an empty cache, so a result never outlives the database it came from. A cache of 1024 entries or more is split into up to 16 independently locked shards, so its eviction order is close to, not exactly, least recently used.

| metric | kind | labels |
|---|---|---|
| `cache_hits_total` | counter | _(no labels)_ |
| `cache_misses_total` | counter | _(no labels)_ |

Both appear only with the cache enabled, under the hub's `plugin_maxmind_` prefix.

## Migration from 0.1.0

The 0.2.0 configuration shape replaces the 0.1.0 type-based model entirely. Upgrading is a one-time edit of your hub config and HAProxy variable references.

| 0.1.0 | 0.2.0 |
|---|---|
| `[[plugins.params.databases]]` array with `type = "city"` | `[plugins.params.databases]` table with operator-chosen alias and a `path` field |
| Hard-coded variable bundle (`country_iso_code`, `city_name`, …) | One `[[plugins.params.lookups]]` entry per variable you actually want, with explicit `path` and `output_var` |
| `locale = "de"` | `path = ["city", "names", "de"]` (per-lookup, fully addressable) |
| `fields = [...]` allowlist | Define only the lookups you want — the allowlist is implicit in the lookup definitions |
| Single message name `geoip-lookup` | Operator-chosen `message` per lookup; multiple lookups may share a message name |

The 0.1.0 keys (`type`, `locale`, `fields`) are not accepted by 0.2.0 — the plugin fails fast at init with an error pointing back at this section.

## Performance

Single-database lookup against a loaded MMDB stays well under 1 ms p99 on commodity hardware. Adding a second lookup against the same already-loaded database carries no additional load cost; the file is opened once regardless of how many lookups reference it.

Measured with a synthetic 220 MiB City-shaped database on a local NVMe disk, one `["city", "names", "en"]` lookup per address:

| case | p50 | p99 |
|---|---|---|
| mapped, cached pages (the normal case) | 1.4 µs | 2.8 µs |
| read into memory (`mmap = false`) | 1.3 µs | 2.5 µs |
| lookup cache hit | 0.3 µs | 0.7 µs |
| first lookup on dropped pages (2 to 6 disk reads) | 18 ms | 83 ms |

Loading the file reads it into the page cache, about 0.3 s for this file. Pages dropped under memory pressure cost a few disk reads per lookup until they are cached again; how long depends on the disk.

## Development

### Commands

```bash
cargo build --release            # Build plugin .so
cargo test                       # Unit + integration tests
cargo bench                      # Criterion microbenchmarks
cargo clippy -- -D warnings      # Lint
```

### Project Structure

```
src/
  lib.rs              Module declarations
  plugin.rs           SpoePlugin glue + process_message routing
  config.rs           PluginConfig, DatabaseEntry, Lookup parsing & validation
  lookup.rs           LoadedDatabases (mapped or read), LookupRouter, execute_lookup
  cache.rs            Sharded LRU cache of lookup results
  path.rs             AnyLeaf decoder + field-path compilation
  ip.rs               SpoeValue → IpAddr conversion
  warn_log.rs         Bounded warn-once helper

tests/
  lookup_test.rs      Field-path traversal across all primitive leaf types
  plugin_test.rs      Config parsing, IP extraction, schema, end-to-end routing
  fixtures/           MaxMind test MMDB files (git submodule)

benches/
  lookup_bench.rs     Criterion microbenchmarks
```

## License

Licensed under the [Apache License 2.0](LICENSE).
