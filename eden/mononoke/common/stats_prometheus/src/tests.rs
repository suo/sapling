/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Barrier;
use std::thread;
use std::time::Duration;

use fbinit::FacebookInit;
use mononoke_macros::mononoke;
use stats::prelude::*;
use stats_traits::stat_types::SingletonCounter;
use stats_traits::stats_manager::AggregationType;
use stats_traits::stats_manager::BoxStatsManager;
use stats_traits::stats_manager::BucketConfig;
use stats_traits::stats_manager::StatsManager;
use stats_traits::stats_manager::StatsManagerFactory;

use crate::PrometheusStatsFactory;
use crate::Registry;
use crate::backend::SingletonCounterHandle;

/// A sample name with its labels, as written: `name{a="b"}`.
type Samples = BTreeMap<String, f64>;

fn is_name(name: &str, allow_colon: bool) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || (allow_colon && c == ':'))
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || (allow_colon && c == ':'))
}

fn parse_value(value: &str) -> f64 {
    match value {
        "+Inf" => f64::INFINITY,
        "-Inf" => f64::NEG_INFINITY,
        "NaN" => f64::NAN,
        value => value
            .parse()
            .unwrap_or_else(|_| panic!("bad sample value {value:?}")),
    }
}

/// Parse `{a="b",c="d"}`, returning the labels and what follows.
fn parse_labels(text: &str) -> (Vec<(String, String)>, &str) {
    let mut labels = Vec::new();
    let mut rest = text.strip_prefix('{').expect("labels start with {");
    loop {
        if let Some(after) = rest.strip_prefix('}') {
            return (labels, after);
        }
        let (name, after) = rest.split_once("=\"").expect("label has a quoted value");
        assert!(is_name(name, false), "bad label name {name:?}");
        let mut value = String::new();
        let mut chars = after.char_indices();
        let end = loop {
            match chars.next().expect("label value is terminated") {
                (_, '\\') => match chars.next().expect("escape is complete").1 {
                    'n' => value.push('\n'),
                    c @ ('\\' | '"') => value.push(c),
                    c => panic!("bad escape \\{c}"),
                },
                (index, '"') => break index,
                (_, '\n') => panic!("raw newline in label value"),
                (_, c) => value.push(c),
            }
        };
        labels.push((name.to_string(), value));
        rest = &after[end + 1..];
        rest = rest.strip_prefix(',').unwrap_or(rest);
    }
}

/// Parse Prometheus text exposition format, panicking on anything a strict
/// parser rejects: malformed lines, samples outside their family, a family
/// declared twice or split up, duplicate series, or inconsistent histograms.
fn parse_exposition(text: &str) -> Samples {
    assert!(
        text.is_empty() || text.ends_with('\n'),
        "last line is unterminated"
    );
    let mut samples = Samples::new();
    let mut types: HashMap<String, String> = HashMap::new();
    let mut helps: HashSet<String> = HashSet::new();
    let mut closed: HashSet<String> = HashSet::new();
    let mut current: Option<String> = None;
    // Per histogram series (labels without `le`): bucket bounds and counts.
    let mut buckets: HashMap<String, Vec<(f64, f64)>> = HashMap::new();

    for line in text.lines() {
        assert!(!line.is_empty(), "empty line");
        if let Some(comment) = line.strip_prefix("# ") {
            let (keyword, rest) = comment.split_once(' ').expect("comment has a keyword");
            let (name, rest) = rest.split_once(' ').expect("comment has a metric name");
            assert!(is_name(name, true), "bad metric name {name:?}");
            match keyword {
                "HELP" => assert!(helps.insert(name.to_string()), "second HELP for {name}"),
                "TYPE" => {
                    assert!(
                        ["counter", "gauge", "summary", "histogram", "untyped"].contains(&rest),
                        "bad type {rest:?}"
                    );
                    assert!(
                        types.insert(name.to_string(), rest.to_string()).is_none(),
                        "second TYPE for {name}"
                    );
                }
                keyword => panic!("unknown comment {keyword}"),
            }
            if current.as_deref() != Some(name) {
                closed.extend(current.replace(name.to_string()));
                assert!(!closed.contains(name), "family {name} is split up");
            }
            continue;
        }

        let name_end = line.find(['{', ' ']).expect("sample has a value");
        let name = &line[..name_end];
        assert!(is_name(name, true), "bad metric name {name:?}");
        let (labels, rest) = match line[name_end..].starts_with('{') {
            true => parse_labels(&line[name_end..]),
            false => (Vec::new(), &line[name_end..]),
        };
        let value = parse_value(rest.strip_prefix(' ').expect("space before the value"));
        assert!(
            samples
                .insert(line[..line.len() - rest.len()].to_string(), value)
                .is_none(),
            "duplicate series {line}"
        );

        let family = current.as_deref().expect("sample before any TYPE");
        let kind = types.get(family).expect("sample before its TYPE").as_str();
        let suffix = name
            .strip_prefix(family)
            .unwrap_or_else(|| panic!("{name} is outside family {family}"));
        let allowed: &[&str] = match kind {
            "summary" => &["", "_sum", "_count"],
            "histogram" => &["_bucket", "_sum", "_count"],
            _ => &[""],
        };
        assert!(
            allowed.contains(&suffix),
            "{name} is not a {kind} sample of {family}"
        );
        if kind == "counter" {
            assert!(value >= 0.0, "negative counter {line}");
        }

        let mut names = HashSet::new();
        for (label, _) in &labels {
            assert!(names.insert(label), "duplicate label in {line}");
        }
        if kind == "histogram" {
            let series: Vec<String> = labels
                .iter()
                .filter(|(label, _)| label != "le")
                .map(|(label, value)| format!("{label}={value:?}"))
                .collect();
            let series = format!("{family}{{{}}}", series.join(","));
            let entry = buckets.entry(series).or_default();
            match suffix {
                "_bucket" => {
                    let le = labels
                        .iter()
                        .find(|(label, _)| label == "le")
                        .expect("bucket has le");
                    let bound = parse_value(&le.1);
                    if let Some((last_bound, last_count)) = entry.last() {
                        assert!(bound > *last_bound, "buckets out of order in {line}");
                        assert!(value >= *last_count, "bucket counts decrease in {line}");
                    }
                    entry.push((bound, value));
                }
                "_count" => {
                    let (bound, count) = entry.last().expect("count follows the buckets");
                    assert!(bound.is_infinite(), "no +Inf bucket before {line}");
                    assert_eq!(
                        *count, value,
                        "count differs from the +Inf bucket in {line}"
                    );
                }
                _ => {}
            }
        }
    }
    for family in types.keys() {
        assert!(helps.contains(family), "no HELP for {family}");
    }
    samples
}

fn render(registry: &Registry) -> Samples {
    let mut out = String::new();
    registry.render(&mut out);
    parse_exposition(&out)
}

fn manager(registry: &Registry) -> BoxStatsManager {
    PrometheusStatsFactory::new(registry.clone()).create()
}

fn sample(samples: &Samples, key: &str) -> f64 {
    *samples
        .get(key)
        .unwrap_or_else(|| panic!("no {key} in {:#?}", samples.keys()))
}

use AggregationType::*;

#[mononoke::test]
fn counter_is_exported_as_a_counter() {
    let registry = Registry::new();
    let manager = manager(&registry);
    let counter = manager.create_counter("mononoke.test.events");
    counter.increment_value(2);
    counter.increment_value(3);
    // A second handle, as another thread would create, shares the value.
    manager
        .create_counter("mononoke.test.events")
        .increment_value(1);

    let mut out = String::new();
    registry.render(&mut out);
    assert!(
        out.contains("# TYPE mononoke_test_events_total counter\n"),
        "{out}"
    );
    assert!(out.contains("# HELP mononoke_test_events_total Mononoke stat mononoke.test.events\n"));
    assert_eq!(
        sample(&parse_exposition(&out), "mononoke_test_events_total"),
        6.0
    );

    // A name that already says `total` is not suffixed again.
    manager.create_counter("requests.total").increment_value(1);
    assert_eq!(sample(&render(&registry), "mononoke_requests_total"), 1.0);
}

#[mononoke::test]
fn timeseries_export_follows_the_aggregations() {
    let registry = Registry::new();
    let manager = manager(&registry);

    let sum = manager.create_timeseries("t.bytes", &[Rate, Sum], &[]);
    sum.add_value(10);
    sum.add_value_aggregated(30, 4);

    let count = manager.create_timeseries("t.rejections", &[Count], &[]);
    count.add_value(7);
    count.add_value_aggregated(100, 3);

    let average = manager.create_timeseries("t.duration_us", &[Average, Sum, Count], &[]);
    average.add_value(100);
    average.add_value(300);

    let percent = manager.create_timeseries("t.hit_pct", &[Percent], &[]);
    percent.add_value(1);

    let unspecified = manager.create_timeseries("t.default", &[], &[Duration::from_secs(60)]);
    unspecified.add_value(5);

    let mut out = String::new();
    registry.render(&mut out);
    let samples = parse_exposition(&out);
    assert!(
        out.contains("# TYPE mononoke_t_bytes_total counter\n"),
        "{out}"
    );
    assert_eq!(sample(&samples, "mononoke_t_bytes_total"), 40.0);
    assert!(
        out.contains("# TYPE mononoke_t_rejections_total counter\n"),
        "{out}"
    );
    assert_eq!(sample(&samples, "mononoke_t_rejections_total"), 4.0);
    assert!(
        out.contains("# TYPE mononoke_t_duration_us summary\n"),
        "{out}"
    );
    assert_eq!(sample(&samples, "mononoke_t_duration_us_sum"), 400.0);
    assert_eq!(sample(&samples, "mononoke_t_duration_us_count"), 2.0);
    assert_eq!(sample(&samples, "mononoke_t_hit_pct_sum"), 1.0);
    assert_eq!(sample(&samples, "mononoke_t_hit_pct_count"), 1.0);
    assert_eq!(sample(&samples, "mononoke_t_default_sum"), 5.0);
    assert_eq!(sample(&samples, "mononoke_t_default_count"), 1.0);
}

#[mononoke::test]
fn histogram_buckets_are_cumulative() {
    let registry = Registry::new();
    let manager = manager(&registry);
    let histogram = manager.create_histogram(
        "h.latency_ms",
        &[Average],
        BucketConfig {
            width: 10,
            min: 0,
            max: 50,
        },
        &[50, 99],
    );
    histogram.add_value(-5);
    histogram.add_value(10);
    histogram.add_value(11);
    histogram.add_repeated_value(49, 3);
    histogram.add_value(50);
    histogram.add_value(51);
    histogram.add_value(1_000_000);

    let mut out = String::new();
    registry.render(&mut out);
    let samples = parse_exposition(&out);
    assert!(
        out.contains("# TYPE mononoke_h_latency_ms histogram\n"),
        "{out}"
    );
    let bucket = |le: &str| {
        sample(
            &samples,
            &format!("mononoke_h_latency_ms_bucket{{le=\"{le}\"}}"),
        )
    };
    assert_eq!(bucket("10"), 2.0);
    assert_eq!(bucket("20"), 3.0);
    assert_eq!(bucket("30"), 3.0);
    assert_eq!(bucket("40"), 3.0);
    assert_eq!(bucket("50"), 7.0);
    assert_eq!(bucket("+Inf"), 9.0);
    assert_eq!(sample(&samples, "mononoke_h_latency_ms_count"), 9.0);
    assert_eq!(
        sample(&samples, "mononoke_h_latency_ms_sum"),
        (-5 + 10 + 11 + 3 * 49 + 50 + 51 + 1_000_000) as f64
    );
}

#[mononoke::test]
fn quantile_stat_uses_the_default_buckets() {
    let registry = Registry::new();
    let manager = manager(&registry);
    let quantiles = manager.create_quantile_stat(
        "q.duration_ms",
        &[Average, Sum, Count],
        &[50.0, 99.0],
        &[Duration::from_secs(60)],
    );
    quantiles.add_value(0);
    quantiles.add_value(3);
    quantiles.add_value(700);
    quantiles.add_repeated_value(2_000_000_000, 2);

    let samples = render(&registry);
    let bucket = |le: &str| {
        sample(
            &samples,
            &format!("mononoke_q_duration_ms_bucket{{le=\"{le}\"}}"),
        )
    };
    assert_eq!(bucket("1"), 1.0);
    assert_eq!(bucket("2"), 1.0);
    assert_eq!(bucket("5"), 2.0);
    assert_eq!(bucket("500"), 2.0);
    assert_eq!(bucket("1000"), 3.0);
    assert_eq!(bucket("1000000000"), 3.0);
    assert_eq!(bucket("+Inf"), 5.0);
    assert_eq!(sample(&samples, "mononoke_q_duration_ms_count"), 5.0);
    assert_eq!(
        sample(&samples, "mononoke_q_duration_ms_sum"),
        4_000_000_703.0
    );
    let buckets = samples
        .keys()
        .filter(|key| key.starts_with("mononoke_q_duration_ms_bucket"))
        .count();
    assert_eq!(buckets, 29);
}

#[mononoke::test]
fn singleton_counter_is_a_gauge_that_reads_back() {
    let registry = Registry::new();
    let gauge = SingletonCounterHandle::new(registry.clone(), "s.queue.length");
    let reader = SingletonCounterHandle::new(registry.clone(), "s.queue.length");

    // Never set: no value, no series, no family.
    assert_eq!(gauge.get(), None);
    let mut out = String::new();
    registry.render(&mut out);
    assert!(!out.contains("mononoke_s_queue_length"), "{out}");
    assert_eq!(registry.series(), 0);

    gauge.set(42);
    assert_eq!(gauge.get(), Some(42));
    assert_eq!(
        reader.get(),
        Some(42),
        "handles of one name share the value"
    );
    gauge.increment(-2);
    reader.increment(10);
    assert_eq!(gauge.get(), Some(50));

    let mut out = String::new();
    registry.render(&mut out);
    assert!(
        out.contains("# TYPE mononoke_s_queue_length gauge\n"),
        "{out}"
    );
    assert_eq!(
        sample(&parse_exposition(&out), "mononoke_s_queue_length"),
        50.0
    );

    gauge.set(-7);
    assert_eq!(sample(&render(&registry), "mononoke_s_queue_length"), -7.0);

    // Incrementing an unset gauge starts from zero.
    let other = SingletonCounterHandle::new(registry.clone(), "s.other");
    other.increment(3);
    assert_eq!(other.get(), Some(3));
}

#[mononoke::fbinit_test]
fn singleton_counter_through_the_factory(fb: FacebookInit) {
    let registry = Registry::new();
    let factory = PrometheusStatsFactory::new(registry.clone());
    let counter = factory
        .create_singleton_counter("f.inflight")
        .expect("the factory supplies singleton counters");
    assert_eq!(counter.get_value(fb), None);
    counter.set_value(fb, 5);
    counter.increment_value(fb, 2);
    assert_eq!(counter.get_value(fb), Some(7));
    assert_eq!(sample(&render(&registry), "mononoke_f_inflight"), 7.0);
}

#[mononoke::test]
fn unset_singleton_reads_stats_by_their_exported_keys() {
    let registry = Registry::new();
    let manager = manager(&registry);

    // Created before the stats they name exist.
    let sum = SingletonCounterHandle::new(registry.clone(), "r.bytes_sent.sum.60");
    let all_time = SingletonCounterHandle::new(registry.clone(), "r.bytes_sent.sum");
    let count = SingletonCounterHandle::new(registry.clone(), "r.bytes_sent.count.60");
    let average = SingletonCounterHandle::new(registry.clone(), "r.load.avg.60");
    let percent = SingletonCounterHandle::new(registry.clone(), "r.load.pct");
    let rate = SingletonCounterHandle::new(registry.clone(), "r.bytes_sent.rate");
    let counter = SingletonCounterHandle::new(registry.clone(), "r.events");
    let percentile = SingletonCounterHandle::new(registry.clone(), "r.latency.p99.60");
    let missing = SingletonCounterHandle::new(registry.clone(), "r.nothing.sum.60");
    assert_eq!(sum.get(), None);
    assert_eq!(counter.get(), None);

    let bytes_sent = manager.create_timeseries("r.bytes_sent", &[Sum], &[]);
    bytes_sent.add_value(1000);
    let load = manager.create_timeseries("r.load", &[Average], &[]);
    manager.create_counter("r.events").increment_value(9);
    manager
        .create_quantile_stat("r.latency", &[], &[99.0], &[])
        .add_value(5);

    // The window opens at the first read; later values are inside it.
    assert_eq!(sum.get(), Some(0));
    assert_eq!(average.get(), Some(0));
    bytes_sent.add_value(500);
    bytes_sent.add_value(250);
    load.add_value(40);
    load.add_value(60);
    assert_eq!(sum.get(), Some(750));
    assert_eq!(count.get(), Some(2), "the 60 second window is shared");
    assert_eq!(all_time.get(), Some(1750));
    assert_eq!(average.get(), Some(50));
    assert_eq!(percent.get(), Some(5000));
    assert_eq!(
        rate.get(),
        Some(1750),
        "an all-time rate is over at least one second"
    );
    assert_eq!(counter.get(), Some(9));
    assert_eq!(percentile.get(), None, "histograms are not read back");
    assert_eq!(missing.get(), None);

    // Reads export nothing of their own.
    let samples = render(&registry);
    assert!(
        samples
            .keys()
            .all(|key| !key.contains("_60") && !key.contains("_avg")),
        "{samples:#?}"
    );

    // An explicit write wins over the derived value.
    sum.set(1);
    assert_eq!(sum.get(), Some(1));
}

#[mononoke::test]
fn dynamic_components_become_labels_for_known_families() {
    let registry = Registry::new();
    let manager = manager(&registry);
    for (method, requests) in [("trees", 3), ("files2", 5)] {
        manager
            .create_timeseries(
                &format!("mononoke.edenapi.request.{method}.requests"),
                &[Rate, Sum],
                &[],
            )
            .add_value(requests);
        manager
            .create_quantile_stat(
                &format!("mononoke.edenapi.request.{method}_duration_ms"),
                &[],
                &[],
                &[],
            )
            .add_value(requests);
    }
    manager
        .create_timeseries("mononoke.hooks.my \"hook\"\n.invalid_message", &[Sum], &[])
        .add_value(1);
    for (repo, pushes) in [("team-a", 1), ("team_a", 2), ("team.a", 3)] {
        manager
            .create_timeseries(
                &format!("mononoke.pushrebase.{repo}.conflict_rejections"),
                &[Count],
                &[],
            )
            .add_value_aggregated(0, pushes);
    }
    manager
        .create_timeseries(
            "mononoke.lfs.request.a\\b\"c.download.requests",
            &[Sum],
            &[],
        )
        .add_value(2);

    let mut out = String::new();
    registry.render(&mut out);
    let samples = parse_exposition(&out);
    assert_eq!(
        sample(
            &samples,
            "mononoke_edenapi_request_method_requests_total{method=\"trees\"}"
        ),
        3.0
    );
    assert_eq!(
        sample(
            &samples,
            "mononoke_edenapi_request_method_requests_total{method=\"files2\"}"
        ),
        5.0
    );
    assert_eq!(
        sample(
            &samples,
            "mononoke_edenapi_request_method_duration_ms_bucket{method=\"files2\",le=\"5\"}"
        ),
        1.0
    );
    assert_eq!(
        out.matches("# TYPE mononoke_edenapi_request_method_requests_total counter\n")
            .count(),
        1,
        "one family for all methods"
    );
    assert!(out.contains(
        "# HELP mononoke_edenapi_request_method_requests_total Mononoke stat mononoke.edenapi.request.{method}.{@stat}\n"
    ));
    // No rule: the dynamic part stays in the (sanitized) name.
    assert_eq!(
        sample(&samples, "mononoke_hooks_my_hook_invalid_message_total"),
        1.0
    );
    // Repositories whose names differ only in punctuation are told apart.
    for (repo, pushes) in [("team-a", 1.0), ("team_a", 2.0), ("team.a", 3.0)] {
        let key = format!("mononoke_pushrebase_repo_conflict_rejections_total{{repo=\"{repo}\"}}");
        assert_eq!(sample(&samples, &key), pushes);
    }
    // Label values are escaped, not sanitized.
    assert_eq!(
        sample(
            &samples,
            "mononoke_lfs_request_method_requests_total{repo=\"a\\\\b\\\"c\",method=\"download\"}"
        ),
        2.0
    );
}

#[mononoke::test]
fn colliding_names_stay_distinct_series() {
    let registry = Registry::new();
    let manager = manager(&registry);
    // Same metric name from different stat names and types.
    manager.create_counter("c.x").increment_value(1);
    manager.create_counter("c_x").increment_value(2);
    manager.create_timeseries("c.x", &[Sum], &[]).add_value(4);
    // A gauge named like a histogram's count series.
    manager
        .create_quantile_stat("c.objects", &[], &[], &[])
        .add_value(1);
    SingletonCounterHandle::new(registry.clone(), "c.objects.count").set(8);
    // A summary named like an existing gauge plus suffix.
    SingletonCounterHandle::new(registry.clone(), "c.size.sum").set(16);
    manager
        .create_timeseries("c.size", &[Average], &[])
        .add_value(32);

    let samples = render(&registry);
    assert_eq!(sample(&samples, "mononoke_c_x_total"), 1.0);
    assert_eq!(sample(&samples, "mononoke_c_x_2_total"), 2.0);
    assert_eq!(sample(&samples, "mononoke_c_x_3_total"), 4.0);
    assert_eq!(sample(&samples, "mononoke_c_objects_count"), 1.0);
    assert_eq!(sample(&samples, "mononoke_c_objects_count_2"), 8.0);
    assert_eq!(sample(&samples, "mononoke_c_size_sum"), 16.0);
    assert_eq!(sample(&samples, "mononoke_c_size_2_sum"), 32.0);
    assert_eq!(sample(&samples, "mononoke_c_size_2_count"), 1.0);
}

#[mononoke::test]
fn stats_cannot_take_the_backend_own_names() {
    let registry = Registry::new();
    SingletonCounterHandle::new(registry.clone(), "mononoke.build_info").set(5);
    SingletonCounterHandle::new(registry.clone(), "mononoke.stats_backend.series").set(6);
    let samples = render(&registry);
    assert_eq!(sample(&samples, "mononoke_build_info_2"), 5.0);
    assert_eq!(sample(&samples, "mononoke_stats_backend_series_2"), 6.0);
    assert_eq!(sample(&samples, "mononoke_stats_backend_series"), 2.0);
}

#[mononoke::test]
fn every_line_counts_towards_the_limit() {
    let registry = Registry::new();
    let manager = manager(&registry);
    manager.create_counter("n.counter").increment_value(1);
    assert_eq!(registry.series(), 1);
    manager.create_timeseries("n.sum", &[Sum], &[]).add_value(1);
    assert_eq!(registry.series(), 2);
    manager
        .create_timeseries("n.avg", &[Average], &[])
        .add_value(1);
    assert_eq!(registry.series(), 4);
    manager
        .create_quantile_stat("n.quantiles", &[], &[], &[])
        .add_value(1);
    assert_eq!(registry.series(), 4 + 31);
    SingletonCounterHandle::new(registry.clone(), "n.gauge").set(1);
    assert_eq!(registry.series(), 4 + 31 + 1);

    let mut out = String::new();
    registry.render(&mut out);
    let lines = out
        .lines()
        .filter(|line| line.starts_with("mononoke_n_"))
        .count();
    assert_eq!(lines, registry.series());
    assert_eq!(
        sample(&parse_exposition(&out), "mononoke_stats_backend_series"),
        36.0
    );
}

#[mononoke::test]
fn stats_past_the_limit_are_refused_and_forgotten() {
    let registry = Registry::new();
    registry.set_max_series(10);
    let manager = manager(&registry);
    for junk in 0..10_000 {
        manager
            .create_counter(&format!("junk.{junk}.requests"))
            .increment_value(1);
        manager
            .create_timeseries(&format!("junk.{junk}.bytes"), &[Sum], &[])
            .add_value(1);
        manager
            .create_quantile_stat(&format!("junk.{junk}.ms"), &[], &[], &[])
            .add_value(1);
        SingletonCounterHandle::new(registry.clone(), &format!("junk.{junk}.gauge")).set(1);
    }

    // Eight one-line stats fit: a quarter of the limit is kept for the
    // request and storage stats. The histograms never fit.
    assert_eq!(registry.series(), 8);
    assert_eq!(
        registry.kept_names(),
        8,
        "nothing is kept for a refused stat"
    );
    assert_eq!(registry.refused(), 40_000 - 8);
    let mut out = String::new();
    registry.render(&mut out);
    let samples = parse_exposition(&out);
    let exported = out
        .lines()
        .filter(|line| line.starts_with("mononoke_junk_"))
        .count();
    assert_eq!(exported, 8);
    assert_eq!(sample(&samples, "mononoke_stats_backend_series"), 8.0);
    assert_eq!(
        sample(&samples, "mononoke_stats_backend_refused_stats_total"),
        39_992.0
    );

    // A refused stat reads as absent, not as some other stat's value.
    let late = SingletonCounterHandle::new(registry.clone(), "junk.9999.gauge");
    late.set(11);
    late.increment(1);
    assert_eq!(late.get(), None);
    assert_eq!(
        SingletonCounterHandle::new(registry.clone(), "junk.9999.requests").get(),
        None
    );
    assert_eq!(
        SingletonCounterHandle::new(registry.clone(), "junk.9999.bytes.sum").get(),
        None
    );

    // An error counter of a server is still exported, although it is first
    // used after all of this.
    manager
        .create_timeseries("mononoke.lfs.request.failure_5xx", &[Rate, Sum], &[])
        .add_value(7);
    assert_eq!(
        sample(&render(&registry), "mononoke_lfs_request_failure_5xx_total"),
        7.0
    );
    assert_eq!(registry.series(), 9);

    // A stat that got in keeps working.
    manager.create_counter("junk.0.requests").increment_value(1);
    assert_eq!(
        sample(&render(&registry), "mononoke_junk_0_requests_total"),
        2.0
    );
    assert_eq!(
        SingletonCounterHandle::new(registry.clone(), "junk.0.requests").get(),
        Some(2)
    );
}

#[mononoke::test]
fn repositories_cannot_use_up_the_room_of_other_stats() {
    let registry = Registry::new();
    registry.set_max_series(1000);
    let manager = manager(&registry);
    // Far more repositories than fit, in several per-repository families.
    for repo in 0..5_000 {
        for stat in ["requests", "success", "failure_4xx", "failure_5xx"] {
            manager
                .create_timeseries(
                    &format!("mononoke.lfs.request.junk_{repo}.batch.{stat}"),
                    &[Rate, Sum],
                    &[],
                )
                .add_value(1);
        }
        manager
            .create_histogram(
                &format!("mononoke.lfs.request.junk_{repo}.batch_ms"),
                &[],
                BucketConfig {
                    width: 10,
                    min: 0,
                    max: 500,
                },
                &[],
            )
            .add_value(1);
    }
    assert!(registry.series() <= 500, "{}", registry.series());
    assert!(registry.series() > 480, "{}", registry.series());
    let per_repo = registry.series();
    let kept = registry.kept_names();
    let refused = registry.refused();

    // Stats without a repository label still get in: error counters that
    // are created on their first error, per-method stats, histograms.
    manager
        .create_timeseries("mononoke.lfs.request.failure_5xx", &[Rate, Sum], &[])
        .add_value(7);
    manager
        .create_timeseries(
            "mononoke.edenapi.request.trees.failure_5xx",
            &[Rate, Sum],
            &[],
        )
        .add_value(3);
    manager
        .create_quantile_stat("mononoke.edenapi.request.trees_duration_ms", &[], &[], &[])
        .add_value(1);
    // And so do stats of no particular family.
    manager
        .create_counter("mononoke.app.repos_built")
        .increment_value(1);
    assert_eq!(registry.refused(), refused);

    let samples = render(&registry);
    assert_eq!(
        sample(&samples, "mononoke_lfs_request_failure_5xx_total"),
        7.0
    );
    assert_eq!(
        sample(
            &samples,
            "mononoke_edenapi_request_method_failure_5xx_total{method=\"trees\"}"
        ),
        3.0
    );
    assert_eq!(
        sample(
            &samples,
            "mononoke_edenapi_request_method_duration_ms_count{method=\"trees\"}"
        ),
        1.0
    );
    assert_eq!(registry.series(), per_repo + 2 + 31 + 1);
    assert_eq!(registry.kept_names(), kept + 4);
}

#[mononoke::test]
fn time_since_aggregation_is_exported_once_it_has_run() {
    let registry = Registry::new();
    assert_eq!(registry.since_last_tick(), None);
    assert!(!render(&registry).contains_key("mononoke_stats_backend_seconds_since_aggregation"));

    // The first second of a registry's life has no tick.
    std::thread::sleep(Duration::from_millis(1100));
    registry.tick();
    let since = registry.since_last_tick().expect("ticked");
    assert!(since < Duration::from_secs(1), "{since:?}");
    std::thread::sleep(Duration::from_millis(300));
    let age = sample(
        &render(&registry),
        "mononoke_stats_backend_seconds_since_aggregation",
    );
    assert!((0.3..5.0).contains(&age), "{age}");
}

#[cfg(target_os = "linux")]
#[mononoke::test]
fn stats_are_registered_when_the_program_is_loaded() {
    assert!(crate::registered_at_load());
    // Later calls are harmless.
    crate::register();
    crate::register();
}

#[mononoke::test]
fn counters_never_decrease() {
    let registry = Registry::new();
    let manager = manager(&registry);
    let counter = manager.create_counter("d.counter");
    counter.increment_value(5);
    counter.increment_value(-3);
    let sum = manager.create_timeseries("d.sum", &[Rate, Sum], &[]);
    sum.add_value(5);
    sum.add_value(-3);
    sum.add_value_aggregated(-10, 4);
    let average = manager.create_timeseries("d.average", &[Average], &[]);
    average.add_value(5);
    average.add_value(-8);

    let mut out = String::new();
    registry.render(&mut out);
    let samples = parse_exposition(&out);
    // Counters leave the negative values out and say how many there were.
    assert_eq!(sample(&samples, "mononoke_d_counter_total"), 5.0);
    assert_eq!(sample(&samples, "mononoke_d_sum_total"), 5.0);
    assert_eq!(
        sample(&samples, "mononoke_stats_backend_negative_samples_total"),
        4.0
    );
    // A summary's sum is the plain sum.
    assert_eq!(sample(&samples, "mononoke_d_average_sum"), -3.0);
    // Reading back gives the plain sum too.
    assert_eq!(
        SingletonCounterHandle::new(registry.clone(), "d.counter").get(),
        Some(2)
    );
    assert_eq!(
        SingletonCounterHandle::new(registry.clone(), "d.sum.sum").get(),
        Some(-8)
    );
}

#[mononoke::test]
fn concurrent_writers_lose_nothing() {
    const THREADS: usize = 16;
    const ROUNDS: i64 = 20_000;
    let registry = Registry::new();
    let barrier = Arc::new(Barrier::new(THREADS));
    let threads: Vec<_> = (0..THREADS)
        .map(|thread| {
            let registry = registry.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                // Each thread has its own manager and handles, as with `define_stats!`.
                let manager = manager(&registry);
                barrier.wait();
                let counter = manager.create_counter("p.counter");
                let timeseries = manager.create_timeseries("p.timeseries", &[Average], &[]);
                let histogram = manager.create_quantile_stat("p.histogram", &[], &[], &[]);
                let gauge = SingletonCounterHandle::new(registry.clone(), "p.gauge");
                for round in 0..ROUNDS {
                    counter.increment_value(1);
                    timeseries.add_value(2);
                    histogram.add_value(round % 1000);
                    gauge.increment(1);
                    if round % 1000 == 0 {
                        // New names registered while others write and render.
                        manager
                            .create_counter(&format!("p.dynamic.{thread}.{round}"))
                            .increment_value(1);
                        let mut out = String::new();
                        registry.render(&mut out);
                        parse_exposition(&out);
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("writer thread panicked");
    }

    let total = (THREADS as i64 * ROUNDS) as f64;
    let samples = render(&registry);
    assert_eq!(sample(&samples, "mononoke_p_counter_total"), total);
    assert_eq!(sample(&samples, "mononoke_p_timeseries_sum"), 2.0 * total);
    assert_eq!(sample(&samples, "mononoke_p_timeseries_count"), total);
    assert_eq!(sample(&samples, "mononoke_p_histogram_count"), total);
    assert_eq!(
        sample(&samples, "mononoke_p_histogram_bucket{le=\"1\"}"),
        total / 500.0
    );
    assert_eq!(sample(&samples, "mononoke_p_gauge"), total);
    let dynamic = samples
        .keys()
        .filter(|key| key.starts_with("mononoke_p_dynamic_"))
        .count();
    assert_eq!(dynamic, THREADS * 20);
    // A counter, a summary, a histogram, a gauge and the dynamic counters.
    assert_eq!(registry.series(), 1 + 2 + 31 + 1 + THREADS * 20);
}

#[mononoke::test]
fn empty_registry_renders_only_its_own_metrics() {
    let registry = Registry::new();
    let samples = render(&registry);
    assert_eq!(
        samples.keys().collect::<Vec<_>>(),
        vec![
            "mononoke_stats_backend_negative_samples_total",
            "mononoke_stats_backend_refused_stats_total",
            "mononoke_stats_backend_series"
        ]
    );
}

#[mononoke::test]
#[should_panic(expected = "duplicate series")]
fn test_parser_rejects_duplicates() {
    parse_exposition("# HELP a x\n# TYPE a gauge\na 1\na 2\n");
}

#[mononoke::test]
#[should_panic(expected = "is split up")]
fn test_parser_rejects_split_families() {
    parse_exposition("# HELP a x\n# HELP b y\n# TYPE b gauge\nb 1\n# TYPE a gauge\na 1\n");
}

define_stats! {
    prefix = "mononoke.stats_prometheus.test";
    plain_counter: counter(),
    events: timeseries(Rate, Sum),
    duration_us: timeseries(Average, Sum, Count),
    latency_ms: histogram(10, 0, 100, Average; P 50; P 99),
    size_bytes: quantile_stat(Average, Sum, Count; P 50, P 99; Duration::from_secs(60)),
    inflight: singleton_counter(),
    per_repo: dynamic_timeseries("{}.pushes", (repo: String); Rate, Sum),
    per_repo_gauge: dynamic_singleton_counter("{}.queue", (repo: String)),
    per_method_ms: dynamic_quantile_stat("method.{}.ms", (method: &'static str); Average; P 99; Duration::from_secs(60)),
    readback: dynamic_singleton_counter("{}", (key: String)),
}

// The only test in this crate that uses the process-global factory.
#[mononoke::fbinit_test]
fn define_stats_records_into_the_global_registry(fb: FacebookInit) {
    crate::register();
    crate::register();

    STATS::plain_counter.increment_value(2);
    STATS::events.add_value(3);
    STATS::duration_us.add_value(100);
    STATS::latency_ms.add_value(15);
    STATS::size_bytes.add_value(4096);
    STATS::inflight.set_value(fb, 6);
    STATS::per_repo.add_value(1, ("alpha".to_string(),));
    STATS::per_repo.add_value(1, ("beta".to_string(),));
    STATS::per_repo_gauge.set_value(fb, 9, ("alpha".to_string(),));
    STATS::per_method_ms.add_value(7, ("lookup",));

    // Other threads see and add to the same values.
    thread::spawn(move || {
        STATS::plain_counter.increment_value(1);
        STATS::events.add_value(1);
        STATS::per_repo.add_value(1, ("alpha".to_string(),));
        assert_eq!(
            STATS::per_repo_gauge.get_value(fb, ("alpha".to_string(),)),
            Some(9)
        );
    })
    .join()
    .expect("thread panicked");

    assert_eq!(STATS::inflight.get_value(fb), Some(6));
    assert_eq!(
        STATS::per_repo_gauge.get_value(fb, ("beta".to_string(),)),
        None
    );
    // The way load shedding reads a timeseries back.
    assert_eq!(
        STATS::readback.get_value(fb, ("events.sum".to_string(),)),
        Some(4)
    );

    let text = crate::render_metrics();
    let samples = parse_exposition(&text);
    let value = |name: &str| sample(&samples, &format!("mononoke_stats_prometheus_test_{name}"));
    assert_eq!(value("plain_counter_total"), 3.0);
    assert_eq!(value("events_total"), 4.0);
    assert_eq!(value("duration_us_sum"), 100.0);
    assert_eq!(value("duration_us_count"), 1.0);
    assert_eq!(value("latency_ms_bucket{le=\"20\"}"), 1.0);
    assert_eq!(value("size_bytes_bucket{le=\"5000\"}"), 1.0);
    assert_eq!(value("size_bytes_sum"), 4096.0);
    assert_eq!(value("inflight"), 6.0);
    assert_eq!(value("alpha_pushes_total"), 2.0);
    assert_eq!(value("beta_pushes_total"), 1.0);
    assert_eq!(value("alpha_queue"), 9.0);
    assert_eq!(value("method_lookup_ms_count"), 1.0);
    assert!(text.contains("mononoke_build_info{revision=\""), "{text}");
    assert!(samples.contains_key("process_cpu_seconds_total") || !cfg!(target_os = "linux"));
}
