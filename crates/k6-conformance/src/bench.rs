//! Paired timing runs. A generator that loses requests can look fast, so each run must
//! pass the same traffic checks as the conformance gate before its time counts.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::adapters::{Adapter, k6rs::K6rsAdapter, upstream::UpstreamAdapter};
use crate::expectations::Expectations;
use crate::runner::{ScriptDef, discover_scripts, invoke_against_fresh_fixture, version};
use crate::traffic;

pub struct Config {
    pub upstream_bin: String,
    pub k6rs_bin: String,
    pub scripts_dir: PathBuf,
    pub repeat: usize,
    pub report_json: PathBuf,
}

#[derive(Serialize)]
struct Report {
    upstream: String,
    k6rs: String,
    host: String,
    cpus: usize,
    workloads: Vec<Workload>,
}

#[derive(Serialize)]
struct Workload {
    name: String,
    /// Median seconds over the valid pairs. Absent if there are none.
    upstream_median_s: Option<f64>,
    k6rs_median_s: Option<f64>,
    valid_pairs: usize,
    pairs: Vec<Pair>,
}

#[derive(Serialize)]
struct Pair {
    upstream: Run,
    k6rs: Run,
}

#[derive(Serialize)]
struct Run {
    /// From process start to exit, startup included.
    wall_s: f64,
    /// Why the run does not count. Empty if it does.
    problems: Vec<String>,
}

impl Pair {
    /// Conditions change over time, so a run counts only with its counterpart.
    fn valid(&self) -> bool {
        self.upstream.problems.is_empty() && self.k6rs.problems.is_empty()
    }
}

pub async fn run(cfg: Config) -> Result<()> {
    ensure!(
        !cfg!(debug_assertions),
        "the server is part of the measurement: run this with cargo run --release"
    );
    ensure!(
        !std::path::Path::new(&cfg.k6rs_bin)
            .components()
            .any(|c| c.as_os_str() == "debug"),
        "{} is a debug build",
        cfg.k6rs_bin
    );
    ensure!(cfg.repeat > 0, "--repeat must be at least 1");

    let mut report = Report {
        upstream: version(&cfg.upstream_bin)?,
        k6rs: version(&cfg.k6rs_bin)?,
        host: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        cpus: std::thread::available_parallelism()?.get(),
        workloads: Vec::new(),
    };
    for script in discover_scripts(&cfg.scripts_dir, None)? {
        let mut pairs = Vec::new();
        for i in 0..cfg.repeat {
            let pair = if i % 2 == 0 {
                let upstream = measure(&cfg, &script, false).await;
                let k6rs = measure(&cfg, &script, true).await;
                Pair { upstream, k6rs }
            } else {
                let k6rs = measure(&cfg, &script, true).await;
                let upstream = measure(&cfg, &script, false).await;
                Pair { upstream, k6rs }
            };
            pairs.push(pair);
        }
        report.workloads.push(summarize(script.name, pairs));
    }

    let file = std::fs::File::create(&cfg.report_json)
        .with_context(|| format!("creating {}", cfg.report_json.display()))?;
    serde_json::to_writer_pretty(file, &report)?;
    println!("{} vs {}", report.upstream, report.k6rs);
    for w in &report.workloads {
        println!(
            "{}: {} of {} pairs valid",
            w.name,
            w.valid_pairs,
            w.pairs.len()
        );
        if let (Some(upstream), Some(k6rs)) = (w.upstream_median_s, w.k6rs_median_s) {
            println!("  median: upstream {upstream:.3}s, k6-rs {k6rs:.3}s");
        }
        for run in w.pairs.iter().flat_map(|p| [&p.upstream, &p.k6rs]) {
            for problem in &run.problems {
                println!("  excluded: {problem}");
            }
        }
    }
    ensure!(
        report.workloads.iter().all(|w| w.valid_pairs > 0),
        "a workload has no valid pair, so there is no result for it"
    );
    Ok(())
}

async fn measure(cfg: &Config, script: &ScriptDef, k6rs: bool) -> Run {
    match try_measure(cfg, script, k6rs).await {
        Ok(run) => run,
        Err(error) => Run {
            wall_s: 0.0,
            problems: vec![format!("{error:#}")],
        },
    }
}

async fn try_measure(cfg: &Config, script: &ScriptDef, k6rs: bool) -> Result<Run> {
    let exp = Expectations::load(&script.expectations_path)?;
    let workdir = tempfile::tempdir()?;
    let (bin, side, client) = if k6rs {
        (&cfg.k6rs_bin, "k6rs", Some("hyper"))
    } else {
        (&cfg.upstream_bin, "upstream", None)
    };
    // Recording every sample would measure the output, not the requests.
    let (artifacts, server) = invoke_against_fresh_fixture(
        bin,
        &script.script_path,
        &exp,
        workdir.path(),
        side,
        client,
        false,
    )
    .await?;
    let run = if k6rs {
        K6rsAdapter.adapt(&artifacts)?
    } else {
        UpstreamAdapter.adapt(&artifacts)?
    };
    Ok(Run {
        wall_s: artifacts.wall.as_secs_f64(),
        problems: traffic::verify(side, &run, &server, &exp)
            .into_iter()
            .map(|f| format!("{} {}", f.selector, f.detail))
            .collect(),
    })
}

fn summarize(name: String, pairs: Vec<Pair>) -> Workload {
    let valid: Vec<&Pair> = pairs.iter().filter(|p| p.valid()).collect();
    Workload {
        name,
        upstream_median_s: median(valid.iter().map(|p| p.upstream.wall_s).collect()),
        k6rs_median_s: median(valid.iter().map(|p| p.k6rs.wall_s).collect()),
        valid_pairs: valid.len(),
        pairs,
    }
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let upper = *values.get(values.len() / 2)?;
    let lower = values[(values.len() - 1) / 2];
    Some((lower + upper) / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_pairs_with_a_failed_run() {
        let run = |wall_s, problem: Option<&str>| Run {
            wall_s,
            problems: problem.into_iter().map(String::from).collect(),
        };
        let workload = summarize(
            "w".into(),
            vec![
                Pair {
                    upstream: run(2.0, None),
                    k6rs: run(3.0, None),
                },
                Pair {
                    upstream: run(4.0, None),
                    k6rs: run(5.0, None),
                },
                // Fast because it lost requests.
                Pair {
                    upstream: run(4.0, None),
                    k6rs: run(0.1, Some("requests failed")),
                },
            ],
        );
        assert_eq!(workload.valid_pairs, 2);
        assert_eq!(workload.upstream_median_s, Some(3.0));
        assert_eq!(workload.k6rs_median_s, Some(4.0));
        assert_eq!(summarize("w".into(), vec![]).k6rs_median_s, None);
    }
}
