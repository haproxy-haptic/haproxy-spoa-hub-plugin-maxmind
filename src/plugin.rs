use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use haproxy_spoa_hub_plugin_api::{
    MetricRecorder, ProcessingResult, RVec, SpoeMessage, SpoeValue, TxnVariable, define_plugin,
};

use crate::cache::LookupCache;
use crate::config::PluginConfig;
use crate::ip::spoe_value_to_ip;
use crate::lookup::{
    LoadedDatabases, LookupRouter, LookupStatus, Records, execute_lookup_in, load,
};
use crate::warn_log::WarnOnce;

const WARN_DEDUP_WINDOW: Duration = Duration::from_secs(300);

/// How often the serving instance sets its gauges again.
const GAUGE_REPORT_INTERVAL: Duration = Duration::from_secs(10);

/// Plugin-scoped metric recorder; silent no-op on pre-v0.6 hubs.
static METRICS: MetricRecorder = MetricRecorder::new();

/// Everything one plugin instance serves from. The hub reloads a plugin by
/// creating a new instance in the same process, so this must never be a static.
pub struct PluginState {
    pub databases: LoadedDatabases,
    pub router: LookupRouter,
    pub warn_once: WarnOnce,
    pub cache: Option<LookupCache>,
    /// Wall-clock time this instance loaded its databases, in Unix seconds.
    loaded_at: f64,
    created: Instant,
    /// Milliseconds after `created` at which the gauges were last set.
    last_report_ms: AtomicU64,
    report_interval: Duration,
}

impl PluginState {
    pub fn new(config: PluginConfig) -> Result<Self, String> {
        let cache = LookupCache::new(config.cache_size);
        let (databases, router) = load(config)?;
        Ok(Self::from_parts(databases, router, cache))
    }

    /// The state serving `databases` through `router`, loaded now. Reports its
    /// gauges like every new instance.
    pub fn from_parts(
        databases: LoadedDatabases,
        router: LookupRouter,
        cache: Option<LookupCache>,
    ) -> Self {
        let loaded_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |since| since.as_secs_f64());
        for (alias, _) in &databases.lock_failures {
            METRICS.counter("lock_failures_total", &[("database", alias)], 1);
        }
        let state = Self {
            databases,
            router,
            warn_once: WarnOnce::new(WARN_DEDUP_WINDOW),
            cache,
            loaded_at,
            created: Instant::now(),
            last_report_ms: AtomicU64::new(0),
            report_interval: GAUGE_REPORT_INTERVAL,
        };
        state.report_gauges();
        state
    }

    /// Set this instance's gauges. The instance a reload creates reports its
    /// own state at init; gauges replace what the instance before it reported.
    fn report_gauges(&self) {
        METRICS.gauge("locked_bytes", &[], self.databases.locked_bytes() as f64);
        for (alias, reader) in &self.databases.readers {
            let labels = [("database", alias.as_str())];
            METRICS.gauge(
                "database_build_timestamp_seconds",
                &labels,
                reader.metadata().build_epoch as f64,
            );
            METRICS.gauge("database_loaded_timestamp_seconds", &labels, self.loaded_at);
        }
    }

    /// Set the gauges again at most once per `report_interval`. A reload can
    /// create and initialise an instance that never serves, when the hub keeps
    /// the previous one after a later step of that reload fails; the instance
    /// that serves then corrects what the unused one reported.
    fn refresh_gauges(&self) {
        let now = u64::try_from(self.created.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last = self.last_report_ms.load(Ordering::Relaxed);
        let interval = u64::try_from(self.report_interval.as_millis()).unwrap_or(u64::MAX);
        if now.saturating_sub(last) < interval {
            return;
        }
        if self
            .last_report_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            self.report_gauges();
        }
    }

    /// One lookup's result, from the cache when it holds it.
    fn lookup(
        &self,
        records: &mut Records<'_>,
        idx: usize,
        ip: std::net::IpAddr,
    ) -> (String, LookupStatus) {
        let lookup = self.router.get(idx);
        let Some(cache) = &self.cache else {
            return execute_lookup_in(records, lookup, ip, &self.warn_once);
        };
        if let Some(hit) = cache.get(idx, ip) {
            METRICS.counter("cache_hits_total", &[], 1);
            return hit;
        }
        METRICS.counter("cache_misses_total", &[], 1);
        let result = execute_lookup_in(records, lookup, ip, &self.warn_once);
        cache.insert(idx, ip, result.clone());
        result
    }
}

struct MaxmindPlugin {
    state: Option<PluginState>,
}

/// Core message-processing logic, factored out so integration tests can call it
/// without going through the hub.
pub fn process_message(
    state: &PluginState,
    message: &SpoeMessage,
) -> Result<RVec<TxnVariable>, String> {
    state.refresh_gauges();
    let router = &state.router;
    let warn_once = &state.warn_once;
    let indices = router
        .lookups_for(message.name.as_str())
        .ok_or_else(|| format!("no lookup bound to message '{}'", message.name.as_str()))?;

    let mut variables: RVec<TxnVariable> = RVec::new();
    let mut records = Records::new(&state.databases);

    for &idx in indices {
        let lookup = router.get(idx);

        // Find the configured input argument; missing argument is a hard
        // hub-level error per FR-008 / contracts doc.
        let arg_value = message.get(&lookup.input).ok_or_else(|| {
            format!(
                "lookup '{}' missing required argument '{}'",
                lookup.name, lookup.input
            )
        })?;

        let started = std::time::Instant::now();
        let (value, status) = match spoe_value_to_ip(arg_value) {
            Ok(ip) => state.lookup(&mut records, idx, ip),
            Err(e) => {
                if warn_once.should_warn(&lookup.name, &lookup.path_display) {
                    log::warn!(
                        "lookup '{}': invalid input value for argument '{}': {e}",
                        lookup.name,
                        lookup.input
                    );
                }
                (String::new(), LookupStatus::Error)
            }
        };
        let elapsed = started.elapsed();

        // Hub adds `plugin_maxmind_` prefix. `lookup` is the lookup
        // name (per-config), `status` is one of LookupStatus's
        // bounded set (hit/miss/error). The histogram is unlabelled
        // by lookup because most ops care about overall lookup
        // latency, not per-lookup-name p99 tails.
        METRICS.counter(
            "lookups_total",
            &[("lookup", &*lookup.name), ("status", status.as_str())],
            1,
        );
        METRICS.histogram("lookup_duration_seconds", &[], elapsed.as_secs_f64());

        variables.push(TxnVariable::transaction(
            &*lookup.output_var,
            SpoeValue::String(value.into()),
        ));
        variables.push(TxnVariable::transaction(
            &*lookup.status_var,
            SpoeValue::String(status.as_str().into()),
        ));
    }

    Ok(variables)
}

define_plugin!(MaxmindPlugin, {
    fn new() -> Self {
        MaxmindPlugin { state: None }
    }

    fn init(
        &mut self,
        context: &PluginContext,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let config = PluginConfig::from_context(context)
            .map_err(|e| format!("maxmind plugin configuration error: {e}"))?;

        let n_dbs = config.databases.len();
        let n_lookups = config.lookups.len();
        let cache_size = config.cache_size;
        let state = PluginState::new(config).map_err(|e| format!("maxmind plugin: {e}"))?;

        log::info!(
            "maxmind plugin loaded {n_dbs} database(s) and {n_lookups} lookup(s), cache size {cache_size}"
        );

        self.state = Some(state);
        Ok(())
    }

    fn name(&self) -> &str {
        "maxmind"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn process(
        &self,
        message: &SpoeMessage,
    ) -> Result<ProcessingResult, Box<dyn std::error::Error + Send + Sync>> {
        let state = self
            .state
            .as_ref()
            .ok_or("maxmind plugin not initialized")?;
        let variables = process_message(state, message)?;
        Ok(ProcessingResult { variables })
    }

    fn config_schema(&self) -> Option<&str> {
        Some(PluginConfig::config_schema())
    }

    metrics_static = METRICS;
});

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::sync::{Mutex, Once};

    use haproxy_spoa_hub_plugin_api::{
        ConfigValue, MetricKind, MetricLabel, PluginContext, RHashMap, RSlice, RStr, RString,
    };

    use super::*;

    fn context(output_var: &str) -> PluginContext {
        context_for("city", output_var)
    }

    fn context_for(alias: &str, output_var: &str) -> PluginContext {
        let string = |s: &str| ConfigValue::String(RString::from(s));
        let mut database = RHashMap::new();
        database.insert(
            RString::from("path"),
            string("tests/fixtures/MaxMind-DB/test-data/GeoIP2-City-Test.mmdb"),
        );
        let mut databases = RHashMap::new();
        databases.insert(RString::from(alias), ConfigValue::Table(database));
        let mut lookup = RHashMap::new();
        for (key, value) in [
            ("name", "country"),
            ("message", "geo"),
            ("database", alias),
            ("output_var", output_var),
        ] {
            lookup.insert(RString::from(key), string(value));
        }
        lookup.insert(
            RString::from("path"),
            ConfigValue::Array(vec![string("country"), string("iso_code")].into()),
        );
        let mut config = RHashMap::new();
        config.insert(RString::from("databases"), ConfigValue::Table(databases));
        config.insert(
            RString::from("lookups"),
            ConfigValue::Array(vec![ConfigValue::Table(lookup)].into()),
        );
        PluginContext {
            name: RString::from("maxmind"),
            config,
        }
    }

    fn output_names(plugin: &MaxmindPlugin) -> Vec<String> {
        let mut args = RHashMap::new();
        args.insert(
            RString::from("input"),
            SpoeValue::String(RString::from("2001:218::")),
        );
        let message = SpoeMessage {
            name: RString::from("geo"),
            args,
            stream_id: 1,
            frame_id: 1,
        };
        let result = plugin.__process(&message).expect("process");
        result
            .variables
            .iter()
            .map(|v| v.name.as_str().to_string())
            .collect()
    }

    // The hub reloads a plugin by creating and initialising a new instance in
    // the same process, so each instance must serve its own configuration.
    #[test]
    fn a_reloaded_instance_serves_its_own_configuration() {
        let mut first = MaxmindPlugin::__new();
        first.__init(&context("first")).expect("init first");
        let mut second = MaxmindPlugin::__new();
        second.__init(&context("second")).expect("init second");

        assert_eq!(output_names(&first), ["first", "first_status"]);
        assert_eq!(output_names(&second), ["second", "second_status"]);
    }

    /// Build epoch of the MaxMind-DB test databases (`mmdblookup --verbose`).
    const FIXTURE_BUILD_EPOCH: f64 = 1_770_245_369.0;

    /// Every gauge the plugin set: name, `database` label, value.
    static GAUGES: Mutex<Vec<(String, String, f64)>> = Mutex::new(Vec::new());

    extern "C" fn capture(
        _ctx: *const c_void,
        name: RStr<'_>,
        labels: RSlice<'_, MetricLabel<'_>>,
        value: f64,
        kind: MetricKind,
    ) {
        if !matches!(kind, MetricKind::Gauge) {
            return;
        }
        let database = labels
            .iter()
            .find(|(k, _)| k.as_str() == "database")
            .map(|(_, v)| v.as_str().to_string())
            .unwrap_or_default();
        GAUGES
            .lock()
            .unwrap()
            .push((name.as_str().to_string(), database, value));
    }

    fn install_capture() {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| METRICS.install(capture, std::ptr::null()));
    }

    /// The value the gauge `name` of database `alias` was last set to.
    fn last_gauge(name: &str, alias: &str) -> Option<f64> {
        GAUGES
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(n, a, _)| n == name && a == alias)
            .map(|&(_, _, v)| v)
    }

    fn now_seconds() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    #[test]
    fn init_reports_the_build_time_of_each_database() {
        install_capture();
        let mut plugin = MaxmindPlugin::__new();
        plugin
            .__init(&context_for("build_time", "country"))
            .expect("init");

        assert_eq!(
            last_gauge("database_build_timestamp_seconds", "build_time"),
            Some(FIXTURE_BUILD_EPOCH)
        );
    }

    #[test]
    fn init_reports_when_the_instance_loaded_each_database() {
        install_capture();
        let before = now_seconds();
        let mut plugin = MaxmindPlugin::__new();
        plugin
            .__init(&context_for("load_time", "country"))
            .expect("init");
        let after = now_seconds();

        let loaded =
            last_gauge("database_loaded_timestamp_seconds", "load_time").expect("loaded gauge set");
        assert!(
            (before..=after).contains(&loaded),
            "{loaded} not within [{before}, {after}]"
        );
    }

    // A reload whose new instance never serves (the hub kept the old one)
    // must not leave the gauges describing the unused instance.
    #[test]
    fn the_serving_instance_reports_its_databases_again() {
        install_capture();
        let gauge = "database_loaded_timestamp_seconds";
        let mut first = MaxmindPlugin::__new();
        first
            .__init(&context_for("serving", "country"))
            .expect("init first");
        let first_loaded = last_gauge(gauge, "serving").expect("first reported");
        std::thread::sleep(Duration::from_millis(5));
        let mut second = MaxmindPlugin::__new();
        second
            .__init(&context_for("serving", "country"))
            .expect("init second");
        let second_loaded = last_gauge(gauge, "serving").expect("second reported");
        assert!(second_loaded > first_loaded);

        first.state.as_mut().unwrap().report_interval = Duration::ZERO;
        output_names(&first);

        assert_eq!(last_gauge(gauge, "serving"), Some(first_loaded));
    }
}
