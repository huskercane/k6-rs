use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// Top-level test configuration, parsed from k6 script `export const options`.
#[derive(Debug, Clone)]
pub struct TestConfig {
    pub setup_timeout: Duration,
    pub teardown_timeout: Duration,
    pub vus: u32,
    pub duration: Duration,
    /// Top-level `options.iterations` — when set without an explicit `scenarios`
    /// block, the default scenario becomes shared-iterations rather than
    /// constant-vus. Matches upstream k6 behavior.
    pub iterations: Option<u32>,
    pub scenarios: HashMap<String, ScenarioConfig>,
    pub discard_response_bodies: bool,
    pub max_redirects: Option<u32>,
    pub user_agent: Option<String>,
    pub batch: usize,
    pub batch_per_host: usize,
    pub no_connection_reuse: bool,
    pub no_vu_connection_reuse: bool,
    pub insecure_skip_tls_verify: bool,
    /// CG-4: thresholds now carry per-entry `abort_on_fail` +
    /// `delay_abort_eval` config alongside the expression. Parsed from
    /// either the legacy string form or the object form — see
    /// `parse_thresholds`.
    pub thresholds: HashMap<String, Vec<crate::thresholds::Threshold>>,
    /// TLS minimum version: "tls1.0", "tls1.1", "tls1.2", "tls1.3"
    pub tls_version: Option<TlsVersionConfig>,
    /// DNS configuration
    pub dns: Option<DnsConfig>,
    /// Block requests to these IP ranges (CIDR notation)
    pub blacklist_ips: Vec<String>,
    /// Block requests to these hostnames (supports * wildcards)
    pub block_hostnames: Vec<String>,
    /// Static hostname → IP mappings
    pub hosts: HashMap<String, String>,
    /// Log full HTTP request/response: "", "full"
    pub http_debug: Option<String>,
    /// Treat HTTP errors as exceptions
    pub throw: bool,
    /// Redirect console output to file path
    pub console_output: Option<String>,
    /// Source IP addresses for outgoing requests (round-robin pool)
    pub local_ips: Vec<String>,
    /// Global rate limit (requests per second). 0 = unlimited.
    pub rps: u32,
}

/// TLS version configuration.
#[derive(Debug, Clone)]
pub struct TlsVersionConfig {
    pub min: Option<String>,
    pub max: Option<String>,
}

/// DNS resolver configuration.
#[derive(Debug, Clone)]
pub struct DnsConfig {
    /// TTL for DNS cache: "inf", "0", or duration like "5m"
    pub ttl: Option<String>,
    /// How to select from multiple IPs: "first", "random", "roundRobin"
    pub select: Option<String>,
    /// IP version policy: "preferIPv4", "preferIPv6", "onlyIPv4", "onlyIPv6", "any"
    pub policy: Option<String>,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            setup_timeout: Duration::from_secs(60),
            teardown_timeout: Duration::from_secs(60),
            vus: 1,
            duration: Duration::from_secs(10),
            iterations: None,
            scenarios: HashMap::new(),
            discard_response_bodies: false,
            max_redirects: None,
            user_agent: None,
            batch: 20,
            batch_per_host: 6,
            no_connection_reuse: false,
            no_vu_connection_reuse: false,
            insecure_skip_tls_verify: false,
            thresholds: HashMap::new(),
            tls_version: None,
            dns: None,
            blacklist_ips: Vec::new(),
            block_hostnames: Vec::new(),
            hosts: HashMap::new(),
            http_debug: None,
            throw: false,
            console_output: None,
            local_ips: Vec::new(),
            rps: 0,
        }
    }
}

impl DnsConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(select) = &self.select {
            match select.as_str() {
                "first" | "random" | "roundRobin" => {}
                _ => bail!("invalid dns.select: {select}"),
            }
        }
        if let Some(policy) = &self.policy {
            match policy.as_str() {
                "preferIPv4" | "preferIPv6" | "onlyIPv4" | "onlyIPv6" | "any" => {}
                _ => bail!("invalid dns.policy: {policy}"),
            }
        }
        if let Some(ttl) = &self.ttl {
            if ttl != "inf" {
                parse_duration(ttl).with_context(|| format!("invalid dns.ttl: {ttl}"))?;
            }
        }
        Ok(())
    }
}

/// Configuration for a single scenario/executor.
#[derive(Debug, Clone)]
pub struct ScenarioConfig {
    pub executor: ExecutorType,
    pub exec: Option<String>,
    pub start_time: Duration,
    pub graceful_stop: Duration,
    pub env: HashMap<String, String>,
    pub tags: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExecutorType {
    ConstantVus {
        vus: u32,
        duration: Duration,
    },
    RampingVus {
        start_vus: u32,
        stages: Vec<Stage>,
        graceful_ramp_down: Duration,
    },
    ConstantArrivalRate {
        rate: u32,
        time_unit: Duration,
        duration: Duration,
        pre_allocated_vus: u32,
        max_vus: Option<u32>,
    },
    RampingArrivalRate {
        start_rate: u32,
        stages: Vec<Stage>,
        time_unit: Duration,
        pre_allocated_vus: u32,
        max_vus: Option<u32>,
    },
    PerVuIterations {
        vus: u32,
        iterations: u32,
        max_duration: Duration,
    },
    SharedIterations {
        vus: u32,
        iterations: u32,
        max_duration: Duration,
    },
}

/// Unknown executor names fail during script initialization in upstream k6.
/// Kept typed so frontends can report its exit code without matching strings.
#[derive(Debug)]
pub struct UnknownExecutor(pub String);

impl std::fmt::Display for UnknownExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown executor type '{}'", self.0)
    }
}

impl std::error::Error for UnknownExecutor {}

#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    pub duration: Duration,
    pub target: u32,
}

/// Parse a k6 duration string like "30s", "5m", "1h30m", "100ms".
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty duration string");
    }

    if s.starts_with('-') {
        bail!("duration must be non-negative: {s}");
    }

    if s.chars().all(|c| c.is_ascii_digit()) {
        let num: u64 = s.parse()?;
        return Ok(Duration::from_millis(num));
    }
    if s.chars().all(|c| c.is_ascii_digit() || c == '.')
        && s.chars().filter(|&c| c == '.').count() == 1
    {
        let millis: f64 = s
            .parse()
            .with_context(|| format!("invalid number in duration: {s}"))?;
        if millis.is_finite() && millis >= 0.0 {
            return Ok(Duration::from_nanos((millis * 1_000_000.0).round() as u64));
        }
    }

    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_nanos = 0.0f64;

    while i < bytes.len() {
        let number_start = i;
        let mut saw_digit = false;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            saw_digit = true;
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                saw_digit = true;
                i += 1;
            }
        }
        if !saw_digit {
            bail!("invalid number in duration: {s}");
        }
        let number: f64 = s[number_start..i]
            .parse()
            .with_context(|| format!("invalid number in duration: {s}"))?;

        let unit_start = i;
        while i < bytes.len() {
            let c = s[i..].chars().next().unwrap();
            if c.is_ascii_alphabetic() || matches!(c, '\u{b5}' | '\u{3bc}') {
                i += c.len_utf8();
            } else {
                break;
            }
        }
        let unit = &s[unit_start..i];
        if unit.is_empty() {
            bail!("missing duration unit in: {s}");
        }

        let nanos = match unit {
            "ns" => number,
            // The micro sign and the Greek letter.
            "us" | "\u{b5}s" | "\u{3bc}s" => number * 1_000.0,
            "ms" => number * 1_000_000.0,
            "s" => number * 1_000_000_000.0,
            "m" => number * 60.0 * 1_000_000_000.0,
            "h" => number * 60.0 * 60.0 * 1_000_000_000.0,
            "d" => number * 24.0 * 60.0 * 60.0 * 1_000_000_000.0,
            _ => bail!("unknown duration unit: {unit}"),
        };
        total_nanos += nanos;
    }

    if !total_nanos.is_finite() || total_nanos < 0.0 {
        bail!("duration out of range: {s}");
    }
    Ok(Duration::from_nanos(total_nanos.round() as u64))
}

/// Parse a `TestConfig` from a k6 options JSON object.
pub fn parse_options(options: &Value) -> Result<TestConfig> {
    let obj = options
        .as_object()
        .context("options must be a JSON object")?;

    let mut config = TestConfig::default();
    for (name, target) in [
        ("setupTimeout", &mut config.setup_timeout),
        ("teardownTimeout", &mut config.teardown_timeout),
    ] {
        if let Some(value) = obj.get(name) {
            *target = parse_duration(
                value
                    .as_str()
                    .with_context(|| format!("{name} must be a duration string"))?,
            )?;
        }
    }

    if let Some(v) = obj.get("vus") {
        config.vus = v.as_u64().context("vus must be a number")? as u32;
    }

    if let Some(v) = obj.get("duration") {
        let s = v.as_str().context("duration must be a string")?;
        config.duration = parse_duration(s)?;
    }

    if let Some(v) = obj.get("iterations") {
        let n = v.as_u64().context("iterations must be a number")?;
        if n > 0 {
            config.iterations = Some(n as u32);
        }
    }

    if let Some(v) = obj.get("discardResponseBodies") {
        config.discard_response_bodies =
            v.as_bool().context("discardResponseBodies must be bool")?;
    }

    if let Some(v) = obj.get("maxRedirects") {
        config.max_redirects = Some(v.as_u64().context("maxRedirects must be a number")? as u32);
    }

    if let Some(v) = obj.get("userAgent") {
        config.user_agent = Some(
            v.as_str()
                .context("userAgent must be a string")?
                .to_string(),
        );
    }

    for (key, limit) in [
        ("batch", &mut config.batch),
        ("batchPerHost", &mut config.batch_per_host),
    ] {
        if let Some(v) = obj.get(key).filter(|value| !value.is_null()) {
            *limit = v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .with_context(|| format!("{key} must be a non-negative integer"))?;
        }
    }

    if let Some(v) = obj.get("noConnectionReuse") {
        config.no_connection_reuse = v.as_bool().context("noConnectionReuse must be bool")?;
    }

    if let Some(v) = obj.get("noVUConnectionReuse") {
        config.no_vu_connection_reuse = v.as_bool().context("noVUConnectionReuse must be bool")?;
    }

    if let Some(v) = obj.get("insecureSkipTLSVerify") {
        config.insecure_skip_tls_verify =
            v.as_bool().context("insecureSkipTLSVerify must be bool")?;
    }

    if let Some(v) = obj.get("tlsVersion") {
        config.tls_version = Some(parse_tls_version(v)?);
    }

    if let Some(v) = obj.get("dns") {
        config.dns = Some(parse_dns_config(v)?);
    }

    if let Some(v) = obj.get("blacklistIPs") {
        config.blacklist_ips = parse_string_array(v)?;
    }

    if let Some(v) = obj.get("blockHostnames") {
        config.block_hostnames = parse_string_array(v)?;
    }

    if let Some(v) = obj.get("hosts") {
        config.hosts = parse_string_map(Some(v));
    }

    if let Some(v) = obj.get("httpDebug") {
        config.http_debug = Some(v.as_str().unwrap_or("full").to_string());
    }

    if let Some(v) = obj.get("throw") {
        config.throw = v.as_bool().context("throw must be bool")?;
    }

    if let Some(v) = obj.get("consoleOutput") {
        config.console_output = Some(
            v.as_str()
                .context("consoleOutput must be a string")?
                .to_string(),
        );
    }

    if let Some(v) = obj.get("localIPs") {
        config.local_ips = parse_string_array(v)?;
    }

    if let Some(v) = obj.get("rps") {
        config.rps = v.as_u64().context("rps must be a number")? as u32;
    }

    if let Some(v) = obj.get("thresholds") {
        config.thresholds = parse_thresholds(v)
            .map_err(|error| crate::thresholds::InvalidThreshold(format!("{error:#}")))?;
    }

    if let Some(scenarios) = obj.get("scenarios") {
        config.scenarios = parse_scenarios(scenarios)?;
    }

    // If no scenarios defined but vus is set, create a default scenario.
    // Iterations (if set) wins over duration — pick shared-iterations executor,
    // matching upstream k6's behavior for top-level `iterations`. `duration`
    // then acts as the max-duration cap. (CLI -i path in k6-cli/src/main.rs
    // already does this; we just bring the script-options path into line.)
    if config.scenarios.is_empty() && config.vus > 0 {
        let executor = if let Some(iters) = config.iterations {
            ExecutorType::SharedIterations {
                vus: config.vus,
                iterations: iters,
                max_duration: config.duration,
            }
        } else {
            ExecutorType::ConstantVus {
                vus: config.vus,
                duration: config.duration,
            }
        };
        config.scenarios.insert(
            "default".to_string(),
            ScenarioConfig {
                executor,
                exec: None,
                start_time: Duration::ZERO,
                graceful_stop: Duration::from_secs(30),
                env: HashMap::new(),
                tags: HashMap::new(),
            },
        );
    }

    Ok(config)
}

fn parse_thresholds(value: &Value) -> Result<HashMap<String, Vec<crate::thresholds::Threshold>>> {
    if value.is_null() {
        return Ok(HashMap::new());
    }
    let obj = value.as_object().context("thresholds must be an object")?;

    let mut thresholds = HashMap::new();
    for (name, val) in obj {
        let conditions = match val {
            Value::Array(arr) => arr
                .iter()
                .map(|v| parse_one_threshold(name, v))
                .collect::<Result<Vec<_>>>()?,
            Value::Null => Vec::new(),
            // k6 requires an array.
            Value::String(s) => vec![crate::thresholds::Threshold::from_expression(s.clone())],
            _ => bail!(
                "threshold for {name} must be a string, array of strings, or array of objects"
            ),
        };
        thresholds.insert(name.clone(), conditions);
    }
    Ok(thresholds)
}

/// CG-4: parse one entry in a threshold array: an expression such as `"p(95)<2000"`, or
/// an object `{ threshold: "...", abortOnFail: bool, delayAbortEval: "500ms" }`.
///
/// Only wrong types are errors here, because they are errors in k6 even with
/// `--no-thresholds`. A missing expression becomes an empty one, and
/// [`crate::thresholds::validate`] rejects it if thresholds are enabled.
fn parse_one_threshold(metric_name: &str, v: &Value) -> Result<crate::thresholds::Threshold> {
    let empty = serde_json::Map::new();
    let obj = match v {
        Value::String(s) => return Ok(crate::thresholds::Threshold::from_expression(s)),
        Value::Null => &empty,
        Value::Object(obj) => obj,
        _ => bail!("threshold entry for {metric_name} must be a string or object, got {v}"),
    };
    let wrong_type = |name: &str, kind: &str, value: &Value| {
        anyhow::anyhow!("threshold for {metric_name}: {name} must be {kind}, got {value}")
    };
    let mut threshold = crate::thresholds::Threshold::from_expression("");
    // As in k6, the case of a name does not matter, null leaves the default, and of
    // several spellings the last in byte order wins, but all must have the right type.
    let mut fields: Vec<_> = obj.iter().filter(|(_, value)| !value.is_null()).collect();
    fields.sort_by_key(|(name, _)| *name);
    for (name, value) in fields {
        if name.eq_ignore_ascii_case("threshold") {
            let expression = value.as_str();
            threshold.expression = expression
                .ok_or_else(|| wrong_type(name, "a string", value))?
                .to_owned();
        } else if name.eq_ignore_ascii_case("abortOnFail") {
            let abort = value.as_bool();
            threshold.abort_on_fail = abort.ok_or_else(|| wrong_type(name, "a boolean", value))?;
        } else if name.eq_ignore_ascii_case("delayAbortEval") {
            threshold.delay_abort_eval = match value {
                Value::Number(ms) => delay_from_millis(ms.as_f64().unwrap_or(0.0)),
                Value::String(s) => parse_delay(s)
                    .with_context(|| format!("threshold for {metric_name}: {name} {s:?}"))?,
                _ => return Err(wrong_type(name, "a duration", value)),
            };
        }
    }
    Ok(threshold)
}

/// A negative delay is no delay, and one that is too long never ends.
fn delay_from_millis(ms: f64) -> Duration {
    if ms > 0.0 {
        Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(Duration::MAX)
    } else {
        Duration::ZERO
    }
}

/// Parse a number of milliseconds or a duration such as `-1d2h30m`, as k6 does. It is
/// stricter than [`parse_duration`] about spaces and days, and allows a sign.
fn parse_delay(text: &str) -> Result<Duration> {
    if let Some(ms) = crate::go_float::parse(text) {
        return Ok(delay_from_millis(ms));
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    anyhow::ensure!(
        !unsigned.contains(char::is_whitespace),
        "a duration has no spaces"
    );
    // Only whole days, and only before the other units.
    let (days, rest) = match unsigned.split_once('d') {
        Some((days, rest)) => (Some(days), rest),
        None => (None, unsigned),
    };
    anyhow::ensure!(!rest.contains('d'), "days must come first");
    let mut delay = match rest {
        "" if days.is_some() => Duration::ZERO,
        // Without a unit this would be a number, which was ruled out.
        _ if rest.ends_with(|c: char| c.is_ascii_digit() || c == '.') => {
            bail!("missing duration unit")
        }
        _ => parse_duration(rest)?,
    };
    // Where Go's durations end.
    anyhow::ensure!(
        delay <= Duration::from_nanos(1 << 63),
        "duration out of range"
    );
    if let Some(days) = days {
        anyhow::ensure!(
            !days.is_empty() && days.bytes().all(|b| b.is_ascii_digit()),
            "days must be a whole number"
        );
        let seconds = days.parse().unwrap_or(u64::MAX).saturating_mul(24 * 60 * 60);
        delay = delay.saturating_add(Duration::from_secs(seconds));
    }
    Ok(if text.starts_with('-') {
        Duration::ZERO
    } else {
        delay
    })
}

fn parse_scenarios(value: &Value) -> Result<HashMap<String, ScenarioConfig>> {
    let obj = value.as_object().context("scenarios must be an object")?;

    let mut scenarios = HashMap::new();
    for (name, val) in obj {
        let scenario = parse_scenario(val).with_context(|| format!("in scenario '{name}'"))?;
        scenarios.insert(name.clone(), scenario);
    }
    Ok(scenarios)
}

fn parse_scenario(val: &Value) -> Result<ScenarioConfig> {
    let obj = val.as_object().context("scenario must be an object")?;

    let executor_type = obj
        .get("executor")
        .and_then(|v| v.as_str())
        .context("scenario must have an 'executor' string")?;

    let executor = match executor_type {
        "constant-vus" => ExecutorType::ConstantVus {
            vus: get_u32(obj, "vus").unwrap_or(1),
            duration: get_duration(obj, "duration")?,
        },
        "ramping-vus" => ExecutorType::RampingVus {
            start_vus: get_u32(obj, "startVUs").unwrap_or(1),
            stages: parse_stages(obj.get("stages").context("ramping-vus requires 'stages'")?)?,
            graceful_ramp_down: get_duration_or(obj, "gracefulRampDown", Duration::from_secs(30)),
        },
        "constant-arrival-rate" => ExecutorType::ConstantArrivalRate {
            rate: get_u32(obj, "rate").context("constant-arrival-rate requires 'rate'")?,
            time_unit: get_time_unit(obj)?,
            duration: get_duration(obj, "duration")?,
            pre_allocated_vus: get_u32(obj, "preAllocatedVUs")
                .context("constant-arrival-rate requires 'preAllocatedVUs'")?,
            max_vus: get_u32(obj, "maxVUs").ok(),
        },
        "ramping-arrival-rate" => ExecutorType::RampingArrivalRate {
            start_rate: get_u32(obj, "startRate").unwrap_or(0),
            stages: parse_stages(
                obj.get("stages")
                    .context("ramping-arrival-rate requires 'stages'")?,
            )?,
            time_unit: get_time_unit(obj)?,
            pre_allocated_vus: get_u32(obj, "preAllocatedVUs")
                .context("ramping-arrival-rate requires 'preAllocatedVUs'")?,
            max_vus: get_u32(obj, "maxVUs").ok(),
        },
        "per-vu-iterations" => ExecutorType::PerVuIterations {
            vus: get_u32(obj, "vus").unwrap_or(1),
            iterations: get_u32(obj, "iterations").unwrap_or(1),
            max_duration: get_duration_or(obj, "maxDuration", Duration::from_secs(600)),
        },
        "shared-iterations" => ExecutorType::SharedIterations {
            vus: get_u32(obj, "vus").unwrap_or(1),
            iterations: get_u32(obj, "iterations").unwrap_or(1),
            max_duration: get_duration_or(obj, "maxDuration", Duration::from_secs(600)),
        },
        other => return Err(UnknownExecutor(other.to_owned()).into()),
    };

    let exec = obj.get("exec").and_then(|v| v.as_str()).map(String::from);

    let start_time = get_duration_or(obj, "startTime", Duration::ZERO);
    let graceful_stop = get_duration_or(obj, "gracefulStop", Duration::from_secs(30));

    let env = parse_string_map(obj.get("env"));
    let tags = parse_string_map(obj.get("tags"));

    Ok(ScenarioConfig {
        executor,
        exec,
        start_time,
        graceful_stop,
        env,
        tags,
    })
}

fn parse_stages(value: &Value) -> Result<Vec<Stage>> {
    let arr = value.as_array().context("stages must be an array")?;
    arr.iter()
        .map(|v| {
            let obj = v.as_object().context("stage must be an object")?;
            Ok(Stage {
                duration: get_duration(obj, "duration")?,
                target: get_u32(obj, "target").context("stage requires 'target'")?,
            })
        })
        .collect()
}

fn get_u32(obj: &serde_json::Map<String, Value>, key: &str) -> Result<u32> {
    obj.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .context(format!("missing or invalid '{key}'"))
}

fn get_duration(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Duration> {
    let s = obj
        .get(key)
        .and_then(|v| v.as_str())
        .context(format!("missing or invalid '{key}'"))?;
    parse_duration(s)
}

fn get_duration_or(obj: &serde_json::Map<String, Value>, key: &str, default: Duration) -> Duration {
    obj.get(key)
        .and_then(|v| v.as_str())
        .and_then(|s| parse_duration(s).ok())
        .unwrap_or(default)
}

/// The time that an arrival rate refers to. Zero would make the rate infinite.
fn get_time_unit(obj: &serde_json::Map<String, Value>) -> Result<Duration> {
    let time_unit = get_duration_or(obj, "timeUnit", Duration::from_secs(1));
    let zero_number = obj.get("timeUnit").and_then(Value::as_f64) == Some(0.0);
    anyhow::ensure!(
        !time_unit.is_zero() && !zero_number,
        "'timeUnit' must be more than 0"
    );
    Ok(time_unit)
}

fn parse_tls_version(value: &Value) -> Result<TlsVersionConfig> {
    match value {
        Value::String(s) => Ok(TlsVersionConfig {
            min: Some(s.clone()),
            max: Some(s.clone()),
        }),
        Value::Object(obj) => Ok(TlsVersionConfig {
            min: obj.get("min").and_then(|v| v.as_str()).map(String::from),
            max: obj.get("max").and_then(|v| v.as_str()).map(String::from),
        }),
        _ => bail!("tlsVersion must be a string or object with min/max"),
    }
}

fn parse_dns_config(value: &Value) -> Result<DnsConfig> {
    let obj = value.as_object().context("dns must be an object")?;
    let config = DnsConfig {
        ttl: obj.get("ttl").and_then(|v| v.as_str()).map(String::from),
        select: obj.get("select").and_then(|v| v.as_str()).map(String::from),
        policy: obj.get("policy").and_then(|v| v.as_str()).map(String::from),
    };
    config.validate()?;
    Ok(config)
}

fn parse_string_array(value: &Value) -> Result<Vec<String>> {
    let arr = value.as_array().context("expected an array")?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(String::from)
                .context("array elements must be strings")
        })
        .collect()
}

fn parse_string_map(value: Option<&Value>) -> HashMap<String, String> {
    value
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_duration_seconds() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
    }

    #[test]
    fn parse_duration_minutes() {
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
    }

    #[test]
    fn parse_duration_compound() {
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
    }

    #[test]
    fn parse_duration_milliseconds() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
    }

    #[test]
    fn parse_duration_upstream_extended_units() {
        assert_eq!(
            parse_duration("1.12s").unwrap(),
            Duration::from_millis(1120)
        );
        assert_eq!(
            parse_duration("1d24h15m").unwrap(),
            Duration::from_secs(48 * 3600 + 15 * 60)
        );
        assert_eq!(
            parse_duration("2d1ns").unwrap(),
            Duration::from_secs(48 * 3600) + Duration::from_nanos(1)
        );
        assert_eq!(
            parse_duration("1000.001").unwrap(),
            Duration::from_micros(1_000_001)
        );
    }

    #[test]
    fn parse_duration_empty_fails() {
        assert!(parse_duration("").is_err());
    }

    #[test]
    fn parse_duration_unknown_unit_fails() {
        assert!(parse_duration("5fortnights").is_err());
        assert!(parse_duration("-1d2h").is_err());
    }

    #[test]
    fn parse_simple_options() {
        let opts = json!({
            "vus": 10,
            "duration": "30s"
        });

        let config = parse_options(&opts).unwrap();
        assert_eq!(config.vus, 10);
        assert_eq!(config.duration, Duration::from_secs(30));
        // Should create a default constant-vus scenario
        assert_eq!(config.scenarios.len(), 1);
        let default = &config.scenarios["default"];
        assert_eq!(
            default.executor,
            ExecutorType::ConstantVus {
                vus: 10,
                duration: Duration::from_secs(30),
            }
        );
    }

    #[test]
    fn parse_options_with_iterations_builds_shared_iterations_scenario() {
        // Regression: previously top-level `iterations` was silently dropped,
        // causing the conformance harness to see ~475K iterations in 10s
        // instead of stopping at the requested count.
        let opts = json!({
            "vus": 1,
            "iterations": 10,
        });
        let config = parse_options(&opts).unwrap();
        assert_eq!(config.iterations, Some(10));
        assert_eq!(config.scenarios.len(), 1);
        let default = &config.scenarios["default"];
        assert_eq!(
            default.executor,
            ExecutorType::SharedIterations {
                vus: 1,
                iterations: 10,
                max_duration: Duration::from_secs(10), // default duration acts as the cap
            }
        );
    }

    #[test]
    fn parse_options_iterations_zero_is_ignored() {
        let opts = json!({ "vus": 1, "iterations": 0 });
        let config = parse_options(&opts).unwrap();
        assert_eq!(config.iterations, None);
        // Falls back to constant-vus, since zero iterations is meaningless.
        assert!(matches!(
            config.scenarios["default"].executor,
            ExecutorType::ConstantVus { .. }
        ));
    }

    #[test]
    fn parse_options_explicit_scenarios_override_top_level_iterations() {
        // If the script declares scenarios explicitly, top-level iterations
        // is recorded but does not synthesize a default scenario.
        let opts = json!({
            "vus": 1,
            "iterations": 10,
            "scenarios": {
                "custom": {
                    "executor": "constant-vus",
                    "vus": 3,
                    "duration": "5s"
                }
            }
        });
        let config = parse_options(&opts).unwrap();
        assert_eq!(config.iterations, Some(10));
        assert_eq!(config.scenarios.len(), 1);
        assert!(config.scenarios.contains_key("custom"));
        assert!(!config.scenarios.contains_key("default"));
    }

    #[test]
    fn parse_with_thresholds() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "thresholds": {
                "http_req_duration": ["p(95)<2000"],
                "http_req_failed": ["rate<0.01"]
            }
        });

        let config = parse_options(&opts).unwrap();
        assert_eq!(config.thresholds.len(), 2);
        // CG-4: legacy string-form thresholds parse with abort_on_fail=false.
        let dur = &config.thresholds["http_req_duration"];
        assert_eq!(dur.len(), 1);
        assert_eq!(dur[0].expression, "p(95)<2000");
        assert!(!dur[0].abort_on_fail);
        assert_eq!(dur[0].delay_abort_eval, std::time::Duration::ZERO);
    }

    #[test]
    fn parse_with_object_form_thresholds() {
        // CG-4 regression: object-form threshold parses abortOnFail +
        // delayAbortEval. Backward-compatible — string and object forms
        // can interleave in the same array.
        let opts = json!({
            "thresholds": {
                "http_req_failed": [
                    "rate<0.01",
                    { "threshold": "rate<0.02", "abortOnFail": true, "delayAbortEval": "500ms" }
                ]
            }
        });
        let config = parse_options(&opts).unwrap();
        let xs = &config.thresholds["http_req_failed"];
        assert_eq!(xs.len(), 2);
        // String form: defaults.
        assert_eq!(xs[0].expression, "rate<0.01");
        assert!(!xs[0].abort_on_fail);
        assert_eq!(xs[0].delay_abort_eval, std::time::Duration::ZERO);
        // Object form: full config.
        assert_eq!(xs[1].expression, "rate<0.02");
        assert!(xs[1].abort_on_fail);
        assert_eq!(
            xs[1].delay_abort_eval,
            std::time::Duration::from_millis(500)
        );
    }

    #[test]
    fn parse_object_form_threshold_omitted_fields_default() {
        // delayAbortEval omitted → zero (immediate). abortOnFail omitted →
        // false. Only `threshold` is required.
        let opts = json!({
            "thresholds": {
                "checks": [{ "threshold": "rate>0.95" }]
            }
        });
        let config = parse_options(&opts).unwrap();
        let xs = &config.thresholds["checks"];
        assert_eq!(xs[0].expression, "rate>0.95");
        assert!(!xs[0].abort_on_fail);
        assert_eq!(xs[0].delay_abort_eval, std::time::Duration::ZERO);
    }

    #[test]
    fn a_missing_threshold_expression_is_left_to_validation() {
        // --no-thresholds must be able to skip the error.
        let opts = json!({ "thresholds": { "checks": [{ "abortOnFail": true }, null] } });
        let config = parse_options(&opts).unwrap();
        let expressions: Vec<_> = config.thresholds["checks"]
            .iter()
            .map(|t| (t.expression.as_str(), t.abort_on_fail))
            .collect();
        assert_eq!(expressions, [("", true), ("", false)]);
    }

    #[test]
    fn delay_abort_eval_is_read_as_in_k6() {
        let delay = |delay: Value| {
            let threshold = json!({ "threshold": "rate>0", "delayAbortEval": delay });
            let config = parse_options(&json!({ "thresholds": { "checks": [threshold] } }))?;
            anyhow::Ok(config.thresholds["checks"][0].delay_abort_eval)
        };
        for (value, millis) in [
            (json!(1500), 1500),
            (json!(-5), 0),
            (json!(null), 0),
            (json!("1e3"), 1000),
            (json!("1_000"), 1000),
            (json!("+5"), 5),
            (json!("NaN"), 0),
            (json!("2s"), 2000),
            (json!("+1s"), 1000),
            (json!("-1s"), 0),
            (json!("1s500ms"), 1500),
            (json!("1\u{b5}s1\u{3bc}s998us"), 1),
            (json!("+1d2h"), 26 * 60 * 60 * 1000),
        ] {
            let expected = Duration::from_millis(millis);
            assert_eq!(delay(value.clone()).unwrap(), expected, "{value}");
        }
        for value in [json!("inf"), json!("1e30"), json!(1e30)] {
            assert_eq!(delay(value.clone()).unwrap(), Duration::MAX, "{value}");
        }
        for text in [
            "", "x", "s", "+", "- 1s", "+-1s", "--1s", " 1s", "1s ", " 5", "5 ", "1 s", "1.5d",
            "1d1d", "2h1d", "d", "1d5", "1m30", "1D", "1w", "1e3s", "1_000s", "1e999",
            "99999999999h",
        ] {
            assert!(delay(json!(text)).is_err(), "{text:?}");
        }
    }

    #[test]
    fn threshold_fields_ignore_case() {
        let parse = |entry: Value| parse_options(&json!({ "thresholds": { "checks": [entry] } }));
        let config = parse(json!({
            "Threshold": "rate>0", "abortonfail": true, "DELAYABORTEVAL": "1s",
        }))
        .unwrap();
        assert_eq!(
            config.thresholds["checks"],
            [crate::thresholds::Threshold {
                expression: "rate>0".into(),
                abort_on_fail: true,
                delay_abort_eval: Duration::from_secs(1),
            }]
        );
        let both = json!({ "threshold": "rate>0", "abortOnFail": "x", "abortonfail": true });
        assert!(parse(both).is_err());
    }

    #[test]
    fn parse_constant_arrival_rate_scenario() {
        let opts = json!({
            "scenarios": {
                "load": {
                    "executor": "constant-arrival-rate",
                    "rate": 100,
                    "timeUnit": "1s",
                    "duration": "8h",
                    "preAllocatedVUs": 50,
                    "maxVUs": 500
                }
            }
        });

        let config = parse_options(&opts).unwrap();
        let load = &config.scenarios["load"];
        assert_eq!(
            load.executor,
            ExecutorType::ConstantArrivalRate {
                rate: 100,
                time_unit: Duration::from_secs(1),
                duration: Duration::from_secs(8 * 3600),
                pre_allocated_vus: 50,
                max_vus: Some(500),
            }
        );
    }

    #[test]
    fn parse_ramping_vus_scenario() {
        let opts = json!({
            "scenarios": {
                "ramp": {
                    "executor": "ramping-vus",
                    "startVUs": 0,
                    "stages": [
                        { "duration": "1m", "target": 10 },
                        { "duration": "3m", "target": 10 },
                        { "duration": "1m", "target": 0 }
                    ]
                }
            }
        });

        let config = parse_options(&opts).unwrap();
        let ramp = &config.scenarios["ramp"];
        match &ramp.executor {
            ExecutorType::RampingVus {
                start_vus, stages, ..
            } => {
                assert_eq!(*start_vus, 0);
                assert_eq!(stages.len(), 3);
                assert_eq!(stages[0].target, 10);
                assert_eq!(stages[0].duration, Duration::from_secs(60));
            }
            _ => panic!("expected RampingVus"),
        }
    }

    #[test]
    fn parse_multiple_scenarios() {
        let opts = json!({
            "scenarios": {
                "light": {
                    "executor": "ramping-vus",
                    "exec": "lightUserScenario",
                    "startVUs": 0,
                    "stages": [
                        { "duration": "1m", "target": 7 }
                    ]
                },
                "heavy": {
                    "executor": "constant-vus",
                    "vus": 5,
                    "duration": "5m",
                    "env": { "MODE": "heavy" },
                    "tags": { "type": "power" }
                }
            }
        });

        let config = parse_options(&opts).unwrap();
        assert_eq!(config.scenarios.len(), 2);

        let light = &config.scenarios["light"];
        assert_eq!(light.exec, Some("lightUserScenario".to_string()));

        let heavy = &config.scenarios["heavy"];
        assert_eq!(heavy.env.get("MODE").unwrap(), "heavy");
        assert_eq!(heavy.tags.get("type").unwrap(), "power");
    }

    #[test]
    fn parse_discard_response_bodies() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "discardResponseBodies": true
        });

        let config = parse_options(&opts).unwrap();
        assert!(config.discard_response_bodies);
    }

    #[test]
    fn defaults_when_minimal() {
        let opts = json!({});

        let config = parse_options(&opts).unwrap();
        assert_eq!(config.vus, 1);
        assert_eq!(config.duration, Duration::from_secs(10));
        assert!(!config.discard_response_bodies);
    }

    #[test]
    fn unknown_executor_fails() {
        let opts = json!({
            "scenarios": {
                "bad": {
                    "executor": "turbo-mode",
                    "duration": "10s"
                }
            }
        });

        assert!(parse_options(&opts).is_err());
    }

    /// A rate per zero time has no meaning, whatever the rate.
    #[test]
    fn zero_time_unit_fails_for_both_arrival_executors() {
        for rate in [0, 10] {
            for time_unit in [json!("0s"), json!("0ms"), json!(0)] {
                for mut scenario in [
                    json!({ "executor": "constant-arrival-rate", "rate": rate, "duration": "1s" }),
                    json!({
                        "executor": "ramping-arrival-rate",
                        "startRate": rate,
                        "stages": [{ "duration": "1s", "target": rate }],
                    }),
                ] {
                    scenario["preAllocatedVUs"] = json!(1);
                    scenario["timeUnit"] = json!("1ms");
                    let parse = |scenario: &Value| {
                        parse_options(&json!({ "scenarios": { "load": scenario } }))
                    };
                    assert!(parse(&scenario).is_ok(), "{scenario}");
                    scenario["timeUnit"] = time_unit.clone();
                    let error = format!("{:#}", parse(&scenario).expect_err("zero timeUnit"));
                    assert!(error.contains("'load'"), "{error}");
                    assert!(error.contains("timeUnit"), "{error}");
                }
            }
        }
    }

    #[test]
    fn missing_required_field_fails() {
        let opts = json!({
            "scenarios": {
                "bad": {
                    "executor": "constant-arrival-rate",
                    "duration": "10s"
                    // missing rate and preAllocatedVUs
                }
            }
        });

        assert!(parse_options(&opts).is_err());
    }

    #[test]
    fn parses_batch_limits() {
        let defaults = parse_options(&json!({})).unwrap();
        assert_eq!((defaults.batch, defaults.batch_per_host), (20, 6));
        let unset = parse_options(&json!({"batch": null, "batchPerHost": null})).unwrap();
        assert_eq!((unset.batch, unset.batch_per_host), (20, 6));
        let zero = parse_options(&json!({"batch": 0, "batchPerHost": 0})).unwrap();
        assert_eq!((zero.batch, zero.batch_per_host), (0, 0));
        let custom = parse_options(&json!({"batch": 8, "batchPerHost": 3})).unwrap();
        assert_eq!((custom.batch, custom.batch_per_host), (8, 3));
        assert!(parse_options(&json!({"batch": -1})).is_err());
        assert!(parse_options(&json!({"batchPerHost": 2.5})).is_err());
    }

    #[test]
    fn parse_networking_options() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "noConnectionReuse": true,
            "noVUConnectionReuse": true,
            "insecureSkipTLSVerify": true,
            "throw": true,
            "httpDebug": "full",
            "blacklistIPs": ["10.0.0.0/8", "192.168.0.0/16"],
            "blockHostnames": ["*.internal.com", "secret.example.com"],
            "hosts": { "test.local": "127.0.0.1" }
        });

        let config = parse_options(&opts).unwrap();
        assert!(config.no_connection_reuse);
        assert!(config.no_vu_connection_reuse);
        assert!(config.insecure_skip_tls_verify);
        assert!(config.throw);
        assert_eq!(config.http_debug, Some("full".to_string()));
        assert_eq!(config.blacklist_ips.len(), 2);
        assert_eq!(config.block_hostnames.len(), 2);
        assert_eq!(config.hosts.get("test.local").unwrap(), "127.0.0.1");
    }

    #[test]
    fn parse_tls_version_string() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "tlsVersion": "tls1.2"
        });

        let config = parse_options(&opts).unwrap();
        let tls = config.tls_version.unwrap();
        assert_eq!(tls.min, Some("tls1.2".to_string()));
        assert_eq!(tls.max, Some("tls1.2".to_string()));
    }

    #[test]
    fn parse_tls_version_object() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "tlsVersion": { "min": "tls1.2", "max": "tls1.3" }
        });

        let config = parse_options(&opts).unwrap();
        let tls = config.tls_version.unwrap();
        assert_eq!(tls.min, Some("tls1.2".to_string()));
        assert_eq!(tls.max, Some("tls1.3".to_string()));
    }

    #[test]
    fn parse_dns_config() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "dns": {
                "ttl": "5m",
                "select": "random",
                "policy": "preferIPv4"
            }
        });

        let config = parse_options(&opts).unwrap();
        let dns = config.dns.unwrap();
        assert_eq!(dns.ttl, Some("5m".to_string()));
        assert_eq!(dns.select, Some("random".to_string()));
        assert_eq!(dns.policy, Some("preferIPv4".to_string()));
    }

    #[test]
    fn parse_dns_config_rejects_invalid_enums_and_ttl() {
        let bad_select = json!({
            "dns": { "select": "middle" }
        });
        assert!(parse_options(&bad_select).is_err());

        let bad_policy = json!({
            "dns": { "policy": "ipv5" }
        });
        assert!(parse_options(&bad_policy).is_err());

        let bad_ttl = json!({
            "dns": { "ttl": "sometimes" }
        });
        assert!(parse_options(&bad_ttl).is_err());

        let infinite_ttl = json!({
            "dns": { "ttl": "inf", "select": "roundRobin", "policy": "any" }
        });
        assert!(parse_options(&infinite_ttl).is_ok());
    }

    #[test]
    fn parse_console_output() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "consoleOutput": "/tmp/k6_console.log"
        });

        let config = parse_options(&opts).unwrap();
        assert_eq!(
            config.console_output,
            Some("/tmp/k6_console.log".to_string())
        );
    }

    #[test]
    fn parse_local_ips_and_rps() {
        let opts = json!({
            "vus": 1,
            "duration": "10s",
            "localIPs": ["192.168.1.1", "192.168.1.2"],
            "rps": 100
        });

        let config = parse_options(&opts).unwrap();
        assert_eq!(config.local_ips, vec!["192.168.1.1", "192.168.1.2"]);
        assert_eq!(config.rps, 100);
    }

    #[test]
    fn rejects_removed_externally_controlled_executor() {
        let opts = json!({
            "scenarios": {
                "ext": {
                    "executor": "externally-controlled",
                    "vus": 5,
                    "maxVUs": 20,
                    "duration": "10m"
                }
            }
        });

        let error = parse_options(&opts).unwrap_err();
        assert_eq!(error.to_string(), "in scenario 'ext'");
        assert_eq!(
            error.downcast_ref::<UnknownExecutor>().unwrap().to_string(),
            "unknown executor type 'externally-controlled'"
        );
    }
}
