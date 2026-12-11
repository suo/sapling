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
    // Requests to an object store, by store.
    LabelRule {
        template: "mononoke.objectstore.{store*}.{@stat}",
        metric: "mononoke.objectstore.{stat}",
    },
    // SQL queries, by shard and query.
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.error.query.{query}",
        metric: "mononoke.sql_telemetry.query.error",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.error",
        metric: "mononoke.sql_telemetry.error",
    },
    // Failed attempts that are tried again, and lost races between writers.
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.retried.query.{query}",
        metric: "mononoke.sql_telemetry.query.retried",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.retried",
        metric: "mononoke.sql_telemetry.retried",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.conflict.query.{query}",
        metric: "mononoke.sql_telemetry.query.conflict",
    },
    LabelRule {
        template: "mononoke.sql_telemetry.{shard*}.conflict",
        metric: "mononoke.sql_telemetry.conflict",
    },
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
    // The open-source MySQL connector: connections and statements, by
    // database.
    LabelRule {
        template: "sql.mysql_ffi.{database}.{@stat}",
        metric: "sql.mysql_ffi.{stat}",
    },
    // Per-repository stats. A label keeps repositories whose names differ
    // only in punctuation apart, which the mapping of names would not.
    LabelRule {
        template: "mononoke.pushrebase.{repo*}.baseline_replay.{mode}.{outcome}",
        metric: "mononoke.pushrebase.repo.baseline_replay",
    },
    LabelRule {
        template: "mononoke.pushrebase.{repo*}.baseline_resolution_source.{source}",
        metric: "mononoke.pushrebase.repo.baseline_resolution_source",
    },
    LabelRule {
        template: "mononoke.pushrebase.{repo*}.far_root_manifest_check.{outcome}",
        metric: "mononoke.pushrebase.repo.far_root_manifest_check",
    },
    LabelRule {
        template: "mononoke.pushrebase.{repo*}.{@stat}",
        metric: "mononoke.pushrebase.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.bookmark_saturation.{repo*}.{@stat}",
        metric: "mononoke.bookmark_saturation.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.repo_client.push_hook_failure.{repo*}.{hook}",
        metric: "mononoke.repo_client.repo.push_hook_failure",
    },
    LabelRule {
        template: "mononoke.repo_client.push_success.{repo*}",
        metric: "mononoke.repo_client.repo.push_success",
    },
    LabelRule {
        template: "mononoke.repo_client.push_conflicts.{repo*}",
        metric: "mononoke.repo_client.repo.push_conflicts",
    },
    LabelRule {
        template: "mononoke.repo_client.push_error.{repo*}",
        metric: "mononoke.repo_client.repo.push_error",
    },
    LabelRule {
        template: "mononoke.unbundle.processed.{repo*}.{@stat}",
        metric: "mononoke.unbundle.processed.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.unbundle.resolver.{repo*}.{@stat}",
        metric: "mononoke.unbundle.resolver.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.warm_bookmarks_cache.{repo*}.event_router_subscription_failure_count.{reason}",
        metric: "mononoke.warm_bookmarks_cache.repo.event_router_subscription_failure_count",
    },
    LabelRule {
        template: "mononoke.warm_bookmarks_cache.{repo*}.event_router_full_refresh_count.{reason}",
        metric: "mononoke.warm_bookmarks_cache.repo.event_router_full_refresh_count",
    },
    LabelRule {
        template: "mononoke.warm_bookmarks_cache.{repo*}.{@stat}",
        metric: "mononoke.warm_bookmarks_cache.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.app.repo.stats.{repo*}.objects.count",
        metric: "mononoke.app.repo.stats.objects_count",
    },
    LabelRule {
        template: "mononoke.trees.{repo*}.upload_augmented_manifests_{@stat}",
        metric: "mononoke.trees.repo.upload_augmented_manifests_{stat}",
    },
    LabelRule {
        template: "mononoke.hgmanifest_retirement.{repo*}.{@stat}.{switch}",
        metric: "mononoke.hgmanifest_retirement.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.git.server.{repo*}.active_requests",
        metric: "mononoke.git.server.repo.active_requests",
    },
    LabelRule {
        template: "mononoke.git.server.{repo*}.estimated_memory_bytes",
        metric: "mononoke.git.server.repo.estimated_memory_bytes",
    },
    LabelRule {
        template: "mononoke.cas_client.{repo*}.small_blobs.uploaded_bytes",
        metric: "mononoke.cas_client.repo.small_blobs_uploaded_bytes",
    },
    LabelRule {
        template: "mononoke.cas_client.{repo*}.large_blobs.uploaded_bytes",
        metric: "mononoke.cas_client.repo.large_blobs_uploaded_bytes",
    },
    LabelRule {
        template: "mononoke.cas_client.{repo*}.uploaded_bytes",
        metric: "mononoke.cas_client.repo.uploaded_bytes",
    },
    LabelRule {
        template: "mononoke.commit_rate_limit.{repo*}.{limit}.{@stat}",
        metric: "mononoke.commit_rate_limit.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.hg_manifest_read_check.{repo*}.unlabelled_reads",
        metric: "mononoke.hg_manifest_read_check.repo.unlabelled_reads",
    },
    LabelRule {
        template: "mononoke.hg_manifest_read_check.{repo*}.labelled_reads.{label}",
        metric: "mononoke.hg_manifest_read_check.repo.labelled_reads",
    },
    LabelRule {
        template: "mononoke.hg_manifest_read_check.{repo*}.writes.{label}.{operation}",
        metric: "mononoke.hg_manifest_read_check.repo.writes",
    },
    LabelRule {
        template: "mononoke.derived_data.hg_augmented_manifests.{repo*}.{@stat}",
        metric: "mononoke.derived_data.hg_augmented_manifests.repo.{stat}",
    },
    LabelRule {
        template: "mononoke.api.staleness.secs.{repo_id}.{bookmark*}",
        metric: "mononoke.api.staleness.secs",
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
        let resolved = resolve("mononoke.hooks.my-hook.invalid_message");
        assert_eq!(resolved.metric, "mononoke_hooks_my_hook_invalid_message");
        assert!(resolved.labels.is_empty());
        assert_eq!(resolved.origin, "mononoke.hooks.my-hook.invalid_message");
    }

    #[mononoke::test]
    fn repositories_are_labels() {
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
        // Names that the name mapping alone would merge stay apart.
        for repo in ["team-a", "team_a", "team.a", "org/team a"] {
            check(
                &format!("mononoke.pushrebase.{repo}.commits_rebased"),
                "mononoke_pushrebase_repo_commits_rebased",
                &[("repo", repo)],
            );
        }
        check(
            "mononoke.pushrebase.r.baseline_replay.fork_point.ok",
            "mononoke_pushrebase_repo_baseline_replay",
            &[("repo", "r"), ("mode", "fork_point"), ("outcome", "ok")],
        );
        check(
            "mononoke.bookmark_saturation.r.bookmark_move_success_duration_ns",
            "mononoke_bookmark_saturation_repo_bookmark_move_success_duration_ns",
            &[("repo", "r")],
        );
        check(
            "mononoke.repo_client.push_success.my.repo",
            "mononoke_repo_client_repo_push_success",
            &[("repo", "my.repo")],
        );
        check(
            "mononoke.repo_client.push_hook_failure.r.limit_filesize",
            "mononoke_repo_client_repo_push_hook_failure",
            &[("repo", "r"), ("hook", "limit_filesize")],
        );
        check(
            "mononoke.unbundle.resolver.r.total_unbundles",
            "mononoke_unbundle_resolver_repo_total_unbundles",
            &[("repo", "r")],
        );
        check(
            "mononoke.warm_bookmarks_cache.r.max_staleness_secs",
            "mononoke_warm_bookmarks_cache_repo_max_staleness_secs",
            &[("repo", "r")],
        );
        check(
            "mononoke.warm_bookmarks_cache.r.event_router_full_refresh_count.lagging",
            "mononoke_warm_bookmarks_cache_repo_event_router_full_refresh_count",
            &[("repo", "r"), ("reason", "lagging")],
        );
        check(
            "mononoke.warm_bookmarks_cache.global_max_staleness_secs",
            "mononoke_warm_bookmarks_cache_global_max_staleness_secs",
            &[],
        );
        check(
            "mononoke.app.repo.stats.r.objects.count",
            "mononoke_app_repo_stats_objects_count",
            &[("repo", "r")],
        );
        check(
            "mononoke.trees.r.upload_augmented_manifests_build_ms",
            "mononoke_trees_repo_upload_augmented_manifests_build_ms",
            &[("repo", "r")],
        );
        check(
            "mononoke.trees.trees_batch_keys_requested",
            "mononoke_trees_trees_batch_keys_requested",
            &[],
        );
        check(
            "mononoke.hgmanifest_retirement.r.switch_forced_on.scm/mononoke:read_from_augmented",
            "mononoke_hgmanifest_retirement_repo_switch_forced_on",
            &[
                ("repo", "r"),
                ("switch", "scm/mononoke:read_from_augmented"),
            ],
        );
        check(
            "mononoke.git.server.r.active_requests",
            "mononoke_git_server_repo_active_requests",
            &[("repo", "r")],
        );
        check(
            "mononoke.git.server.lfs_redirect.redirect_issued",
            "mononoke_git_server_lfs_redirect_redirect_issued",
            &[],
        );
        check(
            "mononoke.cas_client.r.small_blobs.uploaded_bytes",
            "mononoke_cas_client_repo_small_blobs_uploaded_bytes",
            &[("repo", "r")],
        );
        check(
            "mononoke.commit_rate_limit.r.daily.public_hit",
            "mononoke_commit_rate_limit_repo_public_hit",
            &[("repo", "r"), ("limit", "daily")],
        );
        check(
            "mononoke.hg_manifest_read_check.r.writes.tree.put",
            "mononoke_hg_manifest_read_check_repo_writes",
            &[("repo", "r"), ("label", "tree"), ("operation", "put")],
        );
        check(
            "mononoke.derived_data.hg_augmented_manifests.r.stored_root",
            "mononoke_derived_data_hg_augmented_manifests_repo_stored_root",
            &[("repo", "r")],
        );
        check(
            "mononoke.api.staleness.secs.7.releases/v1.2",
            "mononoke_api_staleness_secs",
            &[("repo_id", "7"), ("bookmark", "releases/v1.2")],
        );
        check(
            "mononoke.sql_telemetry.xdb.main.error",
            "mononoke_sql_telemetry_error",
            &[("shard", "xdb.main")],
        );
        check(
            "mononoke.sql_telemetry.main.error.query.SelectFilenode",
            "mononoke_sql_telemetry_query_error",
            &[("shard", "main"), ("query", "SelectFilenode")],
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
            "sql.mysql_ffi.mononoke_bookmarks.raw_query_ms",
            "mononoke_sql_mysql_ffi_raw_query_ms",
            &[("database", "mononoke_bookmarks")],
        );
        check(
            "sql.mysql_ffi.mononoke.get_connection_ms",
            "mononoke_sql_mysql_ffi_get_connection_ms",
            &[("database", "mononoke")],
        );
        check(
            "mononoke.sql_telemetry.bookmarks@db.example:3306.retried",
            "mononoke_sql_telemetry_retried",
            &[("shard", "bookmarks@db.example:3306")],
        );
        check(
            "mononoke.sql_telemetry.main.retried.query.SelectBookmark",
            "mononoke_sql_telemetry_query_retried",
            &[("shard", "main"), ("query", "SelectBookmark")],
        );
        check(
            "mononoke.sql_telemetry.main.conflict",
            "mononoke_sql_telemetry_conflict",
            &[("shard", "main")],
        );
        check(
            "mononoke.sql_telemetry.main.conflict.query.AddBookmarkLog",
            "mononoke_sql_telemetry_query_conflict",
            &[("shard", "main"), ("query", "AddBookmarkLog")],
        );
        check(
            "mononoke.objectstore.gs.some.bucket.put_ms",
            "mononoke_objectstore_put_ms",
            &[("store", "gs.some.bucket")],
        );
        check(
            "mononoke.objectstore.file.slot_wait_ms",
            "mononoke_objectstore_slot_wait_ms",
            &[("store", "file")],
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
