use std::sync::Arc;

use anyhow::Result;
use rquickjs::{Ctx, Function};

use k6_core::metrics::MetricsRegistry;
use k6_core::output::event_stream::MetricKind;

fn tag_pairs(flat: Vec<String>) -> Vec<(String, String)> {
    let mut flat = flat.into_iter();
    std::iter::from_fn(|| Some((flat.next()?, flat.next()?))).collect()
}

/// Register custom metrics constructors: Trend, Counter, Rate, Gauge.
///
/// Usage in JS:
/// ```js
/// import { Trend, Counter, Rate, Gauge } from 'k6/metrics';
/// const myTrend = new Trend('my_trend');
/// myTrend.add(42);
/// ```
///
/// Since we rewrite imports, these are available as globals.
pub fn register(ctx: &Ctx<'_>, registry: Arc<MetricsRegistry>) -> Result<()> {
    let metadata = registry.clone();
    ctx.globals().set(
        "__metrics_register",
        Function::new(
            ctx.clone(),
            move |name: String, kind: String, is_time: bool| {
                let kind = match kind.as_str() {
                    "counter" => MetricKind::Counter,
                    "gauge" => MetricKind::Gauge,
                    "rate" => MetricKind::Rate,
                    _ => MetricKind::Trend,
                };
                metadata.register(&name, kind, if is_time { "time" } else { "default" });
            },
        )?,
    )?;
    // The natives behind add(). `tags` alternates keys and values.
    {
        let reg = Arc::clone(&registry);
        ctx.globals().set(
            "__metrics_trend_add",
            Function::new(
                ctx.clone(),
                move |name: String, value: f64, tags: Vec<String>| {
                    reg.trend_add_tagged(&name, value, &tag_pairs(tags));
                },
            )?,
        )?;
    }

    {
        let reg = Arc::clone(&registry);
        ctx.globals().set(
            "__metrics_counter_add",
            Function::new(
                ctx.clone(),
                move |name: String, value: f64, tags: Vec<String>| {
                    reg.counter_add_tagged(&name, value, &tag_pairs(tags));
                },
            )?,
        )?;
    }

    {
        let reg = Arc::clone(&registry);
        ctx.globals().set(
            "__metrics_rate_add",
            Function::new(
                ctx.clone(),
                move |name: String, value: f64, tags: Vec<String>| {
                    reg.rate_add_value_tagged(&name, value, &tag_pairs(tags));
                },
            )?,
        )?;
    }

    {
        let reg = Arc::clone(&registry);
        ctx.globals().set(
            "__metrics_gauge_set",
            Function::new(
                ctx.clone(),
                move |name: String, value: f64, tags: Vec<String>| {
                    reg.gauge_set_tagged(&name, value, &tag_pairs(tags));
                },
            )?,
        )?;
    }

    crate::builtin::eval::<()>(&ctx, "k6/metrics", include_str!("metrics_shim.js"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime;

    #[test]
    fn trend_add() {
        let rt = runtime::create_runtime().unwrap();
        let ctx = runtime::create_context(&rt).unwrap();
        let registry = Arc::new(MetricsRegistry::new());

        ctx.with(|ctx| {
            register(&ctx, Arc::clone(&registry)).unwrap();

            ctx.eval::<(), _>(
                r#"
                const myTrend = new Trend('my_trend');
                myTrend.add(100);
                myTrend.add(200);
                myTrend.add(300);
            "#,
            )
            .unwrap();
        });

        let stats = registry.trend_stats("my_trend").unwrap();
        assert_eq!(stats.count, 3);
        assert!((stats.avg - 200.0).abs() < 0.01);
    }

    #[test]
    fn counter_add() {
        let rt = runtime::create_runtime().unwrap();
        let ctx = runtime::create_context(&rt).unwrap();
        let registry = Arc::new(MetricsRegistry::new());

        ctx.with(|ctx| {
            register(&ctx, Arc::clone(&registry)).unwrap();

            ctx.eval::<(), _>(
                r#"
                const myCounter = new Counter('my_counter');
                myCounter.add(1);
                myCounter.add(5);
                myCounter.add(10);
            "#,
            )
            .unwrap();
        });

        assert_eq!(registry.counter_get("my_counter"), 16.0);
    }

    #[test]
    fn rate_add() {
        let rt = runtime::create_runtime().unwrap();
        let ctx = runtime::create_context(&rt).unwrap();
        let registry = Arc::new(MetricsRegistry::new());

        ctx.with(|ctx| {
            register(&ctx, Arc::clone(&registry)).unwrap();

            ctx.eval::<(), _>(
                r#"
                const myRate = new Rate('my_rate');
                myRate.add(true);
                myRate.add(true);
                myRate.add(false);
            "#,
            )
            .unwrap();
        });

        let (rate, passes, total) = registry.rate_get("my_rate");
        assert_eq!(passes, 2);
        assert_eq!(total, 3);
        assert!((rate - 0.6667).abs() < 0.01);
    }

    #[test]
    fn gauge_set() {
        let rt = runtime::create_runtime().unwrap();
        let ctx = runtime::create_context(&rt).unwrap();
        let registry = Arc::new(MetricsRegistry::new());

        ctx.with(|ctx| {
            register(&ctx, Arc::clone(&registry)).unwrap();

            ctx.eval::<(), _>(
                r#"
                const myGauge = new Gauge('my_gauge');
                myGauge.add(42);
                myGauge.add(99);
            "#,
            )
            .unwrap();
        });

        assert!((registry.gauge_get("my_gauge") - 99.0).abs() < 0.01);
    }

    #[test]
    fn metrics_in_check_pattern() {
        let rt = runtime::create_runtime().unwrap();
        let ctx = runtime::create_context(&rt).unwrap();
        let registry = Arc::new(MetricsRegistry::new());

        ctx.with(|ctx| {
            register(&ctx, Arc::clone(&registry)).unwrap();

            // Common pattern: create metric, use in iteration
            ctx.eval::<(), _>(
                r#"
                const apiDuration = new Trend('api_duration');
                const apiErrors = new Rate('api_errors');

                // Simulate an iteration
                apiDuration.add(150);
                apiErrors.add(false); // no error
                apiDuration.add(200);
                apiErrors.add(true); // error!
            "#,
            )
            .unwrap();
        });

        let stats = registry.trend_stats("api_duration").unwrap();
        assert_eq!(stats.count, 2);

        let (rate, _, total) = registry.rate_get("api_errors");
        assert_eq!(total, 2);
        assert!((rate - 0.5).abs() < 0.01);
    }

    const TAGGED: &str = "t{n:1.5,ok:true,region:west}";

    /// Evaluate `script` and return the registry and the script's result.
    fn eval(script: &str) -> (Arc<MetricsRegistry>, String) {
        let rt = runtime::create_runtime().unwrap();
        let ctx = runtime::create_context(&rt).unwrap();
        let registry = Arc::new(MetricsRegistry::with_series([TAGGED], 0));
        let result = ctx.with(|ctx| {
            register(&ctx, Arc::clone(&registry)).unwrap();
            ctx.eval::<String, _>(script).unwrap()
        });
        (registry, result)
    }

    // The expected results are those of k6 v2.4.0.
    #[test]
    fn add_accepts_and_converts_the_values_that_k6_does() {
        let (registry, results) = eval(
            r#"const t = new Trend('t');
            [0, -1, 0.5, true, false, '2', '', [], undefined, null, NaN, 'abc', {}]
                .map(v => t.add(v)).concat(t.add()).map(Number).join('')"#,
        );
        assert_eq!(results, "11111111000000");
        let stats = registry.trend_stats("t").unwrap();
        // 0 - 1 + 0.5 + 1 + 0 + 2 + 0 + 1: an empty array is truthy, so it is 1.
        assert_eq!(stats.count, 8);
        assert_eq!(stats.avg * 8.0, 3.5);
        assert_eq!(stats.min, -1.0);
    }

    #[test]
    fn explicit_zero_is_not_replaced() {
        let (registry, _) = eval("const c = new Counter('c'); c.add(0); c.add(3); c.add(0); ''");
        assert_eq!(registry.counter_get("c"), 3.0);
        let (registry, _) = eval("const r = new Rate('r'); r.add(0); r.add('0'); r.add(-1); ''");
        // As in k6, '0' is truthy and counts.
        assert_eq!(registry.rate_get("r").1, 2);
    }

    #[test]
    fn add_keeps_string_number_and_boolean_tags() {
        let (registry, _) = eval(
            "const t = new Trend('t');
             t.add(1, { region: 'west', n: 1.5, ok: true });
             t.add(2, { region: 'east' }); t.add(3); t.add(4, null); ''",
        );
        let count = |query| registry.trend_stats(query).map_or(0, |s| s.count);
        assert_eq!(count("t"), 4);
        assert_eq!(count(TAGGED), 1);
    }

    #[test]
    fn add_rejects_tags_that_k6_rejects_without_recording() {
        for tag in ["null", "undefined", "{}", "[1]"] {
            let (registry, message) = eval(&format!(
                "const t = new Trend('t');
                 try {{ t.add(1, {{ bad: {tag} }}); 'no error' }} catch (e) {{ e.message }}"
            ));
            assert!(
                message.contains("invalid value for metric tag 'bad'"),
                "{tag}: {message}"
            );
            assert!(registry.trend_stats("t").is_none(), "{tag}");
        }
    }
}
