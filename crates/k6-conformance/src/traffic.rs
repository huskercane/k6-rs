//! Checks of a single run. Two engines can agree and both be wrong, so each run must
//! also match what its script should do, by the server's own count of the requests.

use std::collections::{BTreeMap, BTreeSet};

use crate::canonical::{CanonicalMetricKind, CanonicalRun};
use crate::diff::{DiffFinding, FindingKind};
use crate::expectations::Expectations;
use crate::fixtures::http::ServerTotals;

type Thresholds = BTreeMap<String, BTreeMap<String, bool>>;

/// `side` labels the findings.
pub fn verify(
    side: &str,
    run: &CanonicalRun,
    server: &ServerTotals,
    exp: &Expectations,
) -> Vec<DiffFinding> {
    let mut out = Vec::new();
    let mut push = |kind, subject: &str, detail| {
        out.push(DiffFinding {
            kind,
            selector: format!("<{side}> {subject}"),
            detail,
        });
    };

    if run.exit_code != exp.expected_exit_code {
        let detail = format!("{} (expected {})", run.exit_code, exp.expected_exit_code);
        push(FindingKind::ExitCode, "exit code", detail);
    }

    for (request, expected) in &exp.requests {
        let arrived = server.arrivals.get(request).copied().unwrap_or(0);
        if !expected.contains(arrived) {
            let detail = format!("the server got {arrived} (expected {expected})");
            push(FindingKind::Requests, request, detail);
        }
    }
    for (request, arrived) in &server.arrivals {
        if !exp.requests.contains_key(request) {
            let detail = format!("the server got {arrived} unexpected requests");
            push(FindingKind::Requests, request, detail);
        }
    }

    // Method and status of every request, as client and server saw them. Only the
    // server may know more, about the responses that the end of the run cut off.
    if let Some(stream) = &run.event_stream {
        let mut unreported = 0;
        let keys: BTreeSet<_> = stream
            .requests
            .keys()
            .chain(server.responses.keys())
            .collect();
        for key in keys {
            let client = stream.requests.get(key).copied().unwrap_or(0);
            let answered = server.responses.get(key).copied().unwrap_or(0);
            unreported += answered.saturating_sub(client);
            if client > answered || unreported > exp.interrupted_requests {
                let detail = format!("client reported {client}, server answered {answered}");
                push(FindingKind::Requests, key, detail);
            }
            let status = key.rsplit(' ').next().and_then(|s| s.parse().ok());
            if client > 0 && !matches!(status, Some(200..=399)) {
                let detail = format!("{client} requests without a successful response");
                push(FindingKind::FailedRequests, key, detail);
            }
        }
    }

    // The same totals in the summary, which is aggregated separately. Here every
    // request of every script must succeed.
    let expects_requests = !exp.requests.is_empty();
    let reported = match run.metrics.get("http_reqs").map(|m| &m.kind) {
        Some(CanonicalMetricKind::Counter { count, .. }) => *count as u64,
        _ => 0,
    };
    let answered: u64 = server.responses.values().sum();
    if reported > answered || answered - reported > exp.interrupted_requests {
        let detail = format!("summary reports {reported}, server answered {answered}");
        push(FindingKind::Requests, "http_reqs", detail);
    }
    match run.metrics.get("http_req_failed").map(|m| &m.kind) {
        Some(CanonicalMetricKind::Rate { passes, fails, .. }) => {
            if *passes > 0 {
                let detail = format!("{passes} of {} requests failed", passes + fails);
                push(FindingKind::FailedRequests, "http_req_failed", detail);
            }
            if passes + fails != reported {
                let detail = format!("{} samples for {reported} requests", passes + fails);
                push(FindingKind::Requests, "http_req_failed", detail);
            }
        }
        _ if expects_requests => push(
            FindingKind::FailedRequests,
            "http_req_failed",
            "the metric is missing".into(),
        ),
        _ => {}
    }

    let outcome = |all: &Thresholds, metric, expression| match all
        .get(metric)
        .and_then(|m: &BTreeMap<_, _>| m.get(expression))
    {
        Some(true) => "passed",
        Some(false) => "failed",
        None => "absent",
    };
    let keys: BTreeSet<(&String, &String)> = [&exp.thresholds, &run.thresholds]
        .into_iter()
        .flatten()
        .flat_map(|(metric, outcomes)| outcomes.keys().map(move |e| (metric, e)))
        .collect();
    for (metric, expression) in keys {
        let expected = outcome(&exp.thresholds, metric, expression);
        let actual = outcome(&run.thresholds, metric, expression);
        if actual != expected {
            push(
                FindingKind::Threshold,
                &format!("{metric}: {expression}"),
                format!("{actual} (expected {expected})"),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{CanonicalEventStream, CanonicalMetric};

    fn expectations(extra: &str) -> Expectations {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            tmp.path(),
            format!("{extra}\n[requests]\n\"GET /get\" = 10\n"),
        )
        .unwrap();
        Expectations::load(tmp.path()).unwrap()
    }

    fn server(n: u64) -> ServerTotals {
        ServerTotals {
            arrivals: [("GET /get".into(), n)].into(),
            responses: [("GET 200".into(), n)].into(),
        }
    }

    /// A run whose client reports `ok` successful requests and `lost` without response.
    fn client(ok: u64, lost: u64) -> CanonicalRun {
        let metric = |name: &str, kind| {
            let metric = CanonicalMetric {
                name: name.into(),
                tags: BTreeMap::new(),
                kind,
            };
            (name.to_string(), metric)
        };
        let mut requests = BTreeMap::from([("GET 200".to_string(), ok)]);
        if lost > 0 {
            requests.insert("GET 0".into(), lost);
        }
        CanonicalRun {
            metrics: [
                metric(
                    "http_reqs",
                    CanonicalMetricKind::Counter {
                        count: (ok + lost) as f64,
                        rate: 1.0,
                    },
                ),
                metric(
                    "http_req_failed",
                    CanonicalMetricKind::Rate {
                        rate: lost as f64 / (ok + lost) as f64,
                        passes: lost,
                        fails: ok,
                    },
                ),
            ]
            .into(),
            event_stream: Some(CanonicalEventStream {
                requests,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn kinds(run: &CanonicalRun, server: &ServerTotals, exp: &Expectations) -> Vec<FindingKind> {
        let mut kinds: Vec<_> = verify("x", run, server, exp)
            .iter()
            .map(|f| f.kind)
            .collect();
        kinds.dedup();
        kinds
    }

    #[test]
    fn accepts_successful_traffic() {
        assert_eq!(kinds(&client(10, 0), &server(10), &expectations("")), []);
    }

    #[test]
    fn rejects_requests_that_never_reached_the_server() {
        // The client's own counts look perfect.
        let findings = kinds(&client(10, 0), &server(9), &expectations(""));
        assert_eq!(findings, [FindingKind::Requests]);
        // Both agree, but the script should have sent ten.
        let findings = kinds(&client(9, 0), &server(9), &expectations(""));
        assert_eq!(findings, [FindingKind::Requests]);
    }

    #[test]
    fn rejects_failed_requests_even_if_the_server_got_enough() {
        // As in a retry: ten arrived, but one more was reported with status 0.
        let findings = kinds(&client(10, 1), &server(10), &expectations(""));
        assert!(
            findings.contains(&FindingKind::FailedRequests),
            "{findings:?}"
        );
        // An engine may also answer everything with errors.
        let mut errors = server(10);
        errors.responses = [("GET 500".into(), 10)].into();
        let mut run = client(10, 0);
        run.event_stream.as_mut().unwrap().requests = errors.responses.clone();
        assert_eq!(
            kinds(&run, &errors, &expectations("")),
            [FindingKind::FailedRequests]
        );
    }

    #[test]
    fn rejects_wrong_methods_and_unexpected_routes() {
        let mut server = server(10);
        server.arrivals = [("GET /get".into(), 10), ("POST /get".into(), 1)].into();
        let findings = kinds(&client(10, 0), &server, &expectations(""));
        assert_eq!(findings, [FindingKind::Requests]);
        server.arrivals = [("GET /get".into(), 10)].into();
        server.responses = [("HEAD 200".into(), 10)].into();
        let findings = kinds(&client(10, 0), &server, &expectations(""));
        assert_eq!(findings, [FindingKind::Requests]);
    }

    #[test]
    fn allows_only_the_declared_number_of_interrupted_requests() {
        let exp = expectations("[run]\ninterrupted_requests = 1");
        assert_eq!(kinds(&client(9, 0), &server(10), &exp), []);
        assert_eq!(
            kinds(&client(8, 0), &server(10), &exp),
            [FindingKind::Requests]
        );
        // They can only be missing on the client.
        assert_eq!(
            kinds(&client(11, 0), &server(10), &exp),
            [FindingKind::Requests]
        );
    }

    #[test]
    fn rejects_other_threshold_outcomes() {
        let exp = expectations("[thresholds.http_reqs]\n\"count<5\" = false");
        let outcome = |passed| BTreeMap::from([("count<5".to_string(), passed)]);
        let mut run = client(10, 0);
        for (thresholds, expected) in [
            (BTreeMap::from([("http_reqs".into(), outcome(false))]), 0),
            (BTreeMap::from([("http_reqs".into(), outcome(true))]), 1),
            (BTreeMap::new(), 1),
            (
                BTreeMap::from([
                    ("http_reqs".into(), outcome(false)),
                    ("checks".into(), outcome(true)),
                ]),
                1,
            ),
        ] {
            run.thresholds = thresholds;
            let findings = verify("x", &run, &server(10), &exp);
            assert_eq!(findings.len(), expected, "{findings:?}");
            assert!(findings.iter().all(|f| f.kind == FindingKind::Threshold));
        }
    }
}
