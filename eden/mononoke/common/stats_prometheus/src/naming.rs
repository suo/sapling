/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Mapping from stat names to Prometheus metric names and labels.

use std::sync::LazyLock;

use regex::Regex;

/// Prefix of every metric derived from a stat.
pub const METRIC_PREFIX: &str = "mononoke";

/// Label names and values of one series, in the order the rule lists them.
pub type Labels = Vec<(&'static str, String)>;

/// Map a stat name to a metric name: characters outside `[a-zA-Z0-9_]`
/// become `_`, runs of `_` collapse, and the result starts with `mononoke_`.
pub fn metric_name(stat: &str) -> String {
    let mut out = String::with_capacity(stat.len() + METRIC_PREFIX.len() + 1);
    for c in stat.chars() {
        let c = if c.is_ascii_alphanumeric() { c } else { '_' };
        if c == '_' && (out.is_empty() || out.ends_with('_')) {
            continue;
        }
        out.push(c);
    }
    let name = out.trim_end_matches('_');
    if name == METRIC_PREFIX || name.starts_with("mononoke_") {
        name.to_string()
    } else if name.is_empty() {
        format!("{METRIC_PREFIX}_unnamed")
    } else {
        format!("{METRIC_PREFIX}_{name}")
    }
}

/// A stat name template whose dynamic components become labels.
///
/// In `template`, `{label}` matches one dot-free component, `{label*}`
/// matches one or more components, and `{@part}` matches one component that
/// is substituted into `metric` (written `{part}` there) instead of becoming
/// a label. `metric` is a stat-style name, mapped by [`metric_name`].
pub struct LabelRule {
    pub template: &'static str,
    pub metric: &'static str,
}

/// Rules for the stat families operators chart per method, repo, blobstore,
/// shard or query. Stats that match no rule keep their dynamic components in
/// the metric name. The first matching rule wins.
pub const LABEL_RULES: &[LabelRule] = &[
    // SLAPI (EdenAPI) requests.
    LabelRule {
        template: "mononoke.edenapi.request.{method}.{@stat}",
        metric: "mononoke.edenapi.request.method.{stat}",
    },
    LabelRule {
        template: "mononoke.edenapi.request.{method}_duration_ms",
        metric: "mononoke.edenapi.request.method.duration_ms",
    },
    // Git server requests.
    LabelRule {
        template: "mononoke.git.request.{method}.{@stat}",
        metric: "mononoke.git.request.method.{stat}",
    },
    // LFS server requests: per-repo durations, then per repo and method.
    LabelRule {
        template: "mononoke.lfs.request.{repo*}.{@stat}_ms",
        metric: "mononoke.lfs.request.repo.{stat}_ms",
    },
    LabelRule {
        template: "mononoke.lfs.request.{repo*}.{method}.{@stat}",
        metric: "mononoke.lfs.request.method.{stat}",
    },
    // Source control service methods.
    LabelRule {
        template: "mononoke.scs_server.method.{method}.{@stat}",
        metric: "mononoke.scs_server.method.{stat}",
    },
    // Blobstore operations, by blobstore.
    LabelRule {
        template: "mononoke.blobstore.{blobstore*}.{@stat}",
        metric: "mononoke.blobstore.{stat}",
    },
    // SQL queries, by shard and query.
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.success.query.{query}",
        metric: "mononoke.sql_telemetry.query.success",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.success.instance.{instance}",
        metric: "mononoke.sql_telemetry.instance.success",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.success",
        metric: "mononoke.sql_telemetry.success",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.query.{query}.granularity.{granularity}.instance_type.{instance}.{mode}.completion_time_us",
        metric: "mononoke.sql_telemetry.query.instance.completion_time_us",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.query.{query}.granularity.{granularity}.completion_time_us",
        metric: "mononoke.sql_telemetry.query.completion_time_us",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.{query}.consistent_read.{@stat}",
        metric: "mononoke.sql_telemetry.query.consistent_read.{stat}",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.{query}.{error}.retry_attempts",
        metric: "mononoke.sql_telemetry.query.retry_attempts",
    },
    // Batched lookups and caches, by name.
    LabelRule {
        template: "mononoke.rdv.{name*}.{@stat}",
        metric: "mononoke.rdv.{stat}",
    },
    LabelRule {
        template: "mononoke.cache.{cache*}.{@tier}.{@stat}",
        metric: "mononoke.cache.{tier}.{stat}",
    },
];

enum Capture {
    Label(&'static str),
    Splice(&'static str),
}

struct CompiledRule {
    regex: Regex,
    captures: Vec<Capture>,
    metric: &'static str,
    template: &'static str,
}

impl CompiledRule {
    fn new(rule: &LabelRule) -> Self {
        let mut pattern = String::from("^");
        let mut captures = Vec::new();
        let mut rest = rule.template;
        while let Some(start) = rest.find('{') {
            let end = start
                + rest[start..]
                    .find('}')
                    .unwrap_or_else(|| panic!("unterminated placeholder in {}", rule.template));
            pattern.push_str(&regex::escape(&rest[..start]));
            let placeholder = &rest[start + 1..end];
            if let Some(name) = placeholder.strip_prefix('@') {
                pattern.push_str("([^.]+)");
                captures.push(Capture::Splice(name));
            } else if let Some(name) = placeholder.strip_suffix('*') {
                pattern.push_str("(.+)");
                captures.push(Capture::Label(name));
            } else {
                pattern.push_str("([^.]+)");
                captures.push(Capture::Label(placeholder));
            }
            rest = &rest[end + 1..];
        }
        pattern.push_str(&regex::escape(rest));
        pattern.push('$');
        Self {
            regex: Regex::new(&pattern).expect("label rule compiles to a valid regex"),
            captures,
            metric: rule.metric,
            template: rule.template,
        }
    }

    fn apply(&self, stat: &str) -> Option<Resolved> {
        let found = self.regex.captures(stat)?;
        let mut metric = self.metric.to_string();
        let mut labels = Labels::new();
        for (capture, value) in self.captures.iter().zip(found.iter().skip(1)) {
            let value = value?.as_str();
            match capture {
                Capture::Label(name) => labels.push((name, value.to_string())),
                Capture::Splice(name) => metric = metric.replace(&format!("{{{name}}}"), value),
            }
        }
        Some(Resolved {
            metric: metric_name(&metric),
            labels,
            origin: self.template.to_string(),
        })
    }
}

static COMPILED_RULES: LazyLock<Vec<CompiledRule>> =
    LazyLock::new(|| LABEL_RULES.iter().map(CompiledRule::new).collect());

/// The metric a stat name maps to, before the suffix its type adds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub metric: String,
    pub labels: Labels,
    /// The stat name or rule template, for the HELP line.
    pub origin: String,
}

/// Resolve a stat name to a metric name and labels.
pub fn resolve(stat: &str) -> Resolved {
    COMPILED_RULES
        .iter()
        .find_map(|rule| rule.apply(stat))
        .unwrap_or_else(|| Resolved {
            metric: metric_name(stat),
            labels: Labels::new(),
            origin: stat.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    fn is_valid_metric_name(name: &str) -> bool {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    #[mononoke::test]
    fn names_are_sanitized_and_prefixed() {
        assert_eq!(metric_name("mononoke.app.foo"), "mononoke_app_foo");
        assert_eq!(
            metric_name("scs_server.requests"),
            "mononoke_scs_server_requests"
        );
        assert_eq!(metric_name("a..b//c-d e"), "mononoke_a_b_c_d_e");
        assert_eq!(
            metric_name(".leading.and.trailing."),
            "mononoke_leading_and_trailing"
        );
        assert_eq!(metric_name("9lives"), "mononoke_9lives");
        assert_eq!(metric_name("mononoke"), "mononoke");
        assert_eq!(metric_name(""), "mononoke_unnamed");
        assert_eq!(metric_name("..."), "mononoke_unnamed");
        assert_eq!(metric_name("caf\u{e9}.\u{1f600}.x"), "mononoke_caf_x");
    }

    #[mononoke::test]
    fn names_are_always_valid_and_stable() {
        for stat in [
            "mononoke.blobstore.sqlblob.get",
            "0",
            "_",
            "a b\tc\nd",
            "repo/with/slash.push",
            "quote\"and\\backslash",
            "MixedCase.Stat",
        ] {
            let name = metric_name(stat);
            assert!(is_valid_metric_name(&name), "{stat:?} -> {name:?}");
            assert_eq!(name, metric_name(stat));
            assert_eq!(metric_name(&name), name, "mapping is idempotent");
        }
    }

    #[mononoke::test]
    fn unmatched_stats_keep_dynamic_parts_in_the_name() {
        let resolved = resolve("mononoke.pushrebase.my-repo.commits_rebased");
        assert_eq!(
            resolved.metric,
            "mononoke_pushrebase_my_repo_commits_rebased"
        );
        assert!(resolved.labels.is_empty());
        assert_eq!(
            resolved.origin,
            "mononoke.pushrebase.my-repo.commits_rebased"
        );
    }

    #[mononoke::test]
    fn method_becomes_a_label() {
        let resolved = resolve("mononoke.edenapi.request.trees.requests");
        assert_eq!(resolved.metric, "mononoke_edenapi_request_method_requests");
        assert_eq!(resolved.origin, "mononoke.edenapi.request.{method}.{@stat}");
        assert_eq!(resolved.labels, vec![("method", "trees".to_string())]);

        let resolved = resolve("mononoke.edenapi.request.commit_graph_v2_duration_ms");
        assert_eq!(
            resolved.metric,
            "mononoke_edenapi_request_method_duration_ms"
        );
        assert_eq!(
            resolved.labels,
            vec![("method", "commit_graph_v2".to_string())]
        );

        // Not per-method: a single component after the prefix.
        let resolved = resolve("mononoke.edenapi.request.total_requests");
        assert_eq!(resolved.metric, "mononoke_edenapi_request_total_requests");
        assert!(resolved.labels.is_empty());
    }

    #[mononoke::test]
    fn greedy_label_keeps_dots() {
        let resolved = resolve("mononoke.lfs.request.org/my.repo.download.requests");
        assert_eq!(resolved.metric, "mononoke_lfs_request_method_requests");
        assert_eq!(
            resolved.labels,
            vec![
                ("repo", "org/my.repo".to_string()),
                ("method", "download".to_string())
            ]
        );

        let resolved = resolve("mononoke.blobstore.sqlblob.main.get_ok");
        assert_eq!(resolved.metric, "mononoke_blobstore_get_ok");
        assert_eq!(
            resolved.labels,
            vec![("blobstore", "sqlblob.main".to_string())]
        );

        let resolved = resolve("mononoke.lfs.request.my.repo.download_sha256_ms");
        assert_eq!(
            resolved.metric,
            "mononoke_lfs_request_repo_download_sha256_ms"
        );
        assert_eq!(resolved.labels, vec![("repo", "my.repo".to_string())]);
    }

    #[mononoke::test]
    fn rules_follow_the_stat_templates() {
        let check = |stat: &str, metric: &str, labels: &[(&'static str, &str)]| {
            let resolved = resolve(stat);
            let expected: Labels = labels
                .iter()
                .map(|(name, value)| (*name, value.to_string()))
                .collect();
            assert_eq!(
                (resolved.metric.as_str(), &resolved.labels),
                (metric, &expected),
                "{stat}"
            );
        };
        check(
            "mononoke.git.request.push.failure_5xx",
            "mononoke_git_request_method_failure_5xx",
            &[("method", "push")],
        );
        check(
            "mononoke.scs_server.method.commit_info.duration_ms",
            "mononoke_scs_server_method_duration_ms",
            &[("method", "commit_info")],
        );
        check(
            "mononoke.scs_server.total_request_start",
            "mononoke_scs_server_total_request_start",
            &[],
        );
        check(
            "mononoke.sql_telemetry.xdb.main.success",
            "mononoke_sql_telemetry_success",
            &[("shard", "xdb.main")],
        );
        check(
            "mononoke.sql_telemetry.main.success.query.SelectFilenode",
            "mononoke_sql_telemetry_query_success",
            &[("shard", "main"), ("query", "SelectFilenode")],
        );
        check(
            "mononoke.sql_telemetry.main.success.instance.primary",
            "mononoke_sql_telemetry_instance_success",
            &[("shard", "main"), ("instance", "primary")],
        );
        check(
            "mononoke.sql_telemetry.main.query.Q.granularity.all.completion_time_us",
            "mononoke_sql_telemetry_query_completion_time_us",
            &[("shard", "main"), ("query", "Q"), ("granularity", "all")],
        );
        check(
            "mononoke.sql_telemetry.main.query.Q.granularity.all.instance_type.primary.write.completion_time_us",
            "mononoke_sql_telemetry_query_instance_completion_time_us",
            &[
                ("shard", "main"),
                ("query", "Q"),
                ("granularity", "all"),
                ("instance", "primary"),
                ("mode", "write"),
            ],
        );
        check(
            "mononoke.sql_telemetry.main.Q.consistent_read.missing_hlc",
            "mononoke_sql_telemetry_query_consistent_read_missing_hlc",
            &[("shard", "main"), ("query", "Q")],
        );
        check(
            "mononoke.sql_telemetry.main.Q.deadlock.retry_attempts",
            "mononoke_sql_telemetry_query_retry_attempts",
            &[("shard", "main"), ("query", "Q"), ("error", "deadlock")],
        );
        // No rule for this template: everything stays in the name.
        check(
            "mononoke.sql_telemetry.main.wait_count.io",
            "mononoke_sql_telemetry_main_wait_count_io",
            &[],
        );
        check(
            "mononoke.rdv.bonsai_hg_mapping.hg.reader.keys_dispatched",
            "mononoke_rdv_keys_dispatched",
            &[("name", "bonsai_hg_mapping.hg.reader")],
        );
        check(
            "mononoke.cache.phases.memcache.internal_err",
            "mononoke_cache_memcache_internal_err",
            &[("cache", "phases")],
        );
        check(
            "mononoke.blobstore.cacheblob.blobstore-blobs.get_miss",
            "mononoke_blobstore_get_miss",
            &[("blobstore", "cacheblob.blobstore-blobs")],
        );
    }

    #[mononoke::test]
    fn every_rule_compiles_and_names_its_placeholders() {
        for rule in COMPILED_RULES.iter() {
            for capture in &rule.captures {
                if let Capture::Splice(name) = capture {
                    assert!(
                        rule.metric.contains(&format!("{{{name}}}")),
                        "{} does not use {{{name}}}",
                        rule.template
                    );
                }
            }
        }
    }
}
