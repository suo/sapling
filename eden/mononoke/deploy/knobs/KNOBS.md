# Production JustKnobs

`just_knobs.json` is the knob file a deployment loads with
`--just-knobs-config-path`. `check_knobs.py` checks it against the source.

## Why a server needs the file, and needs it complete

- Without a knob file, an open-source build reads every knob as `false` or
  `0`. Limits read that way refuse work: `scm/mononoke:pushrebase_max_commits_per_request`
  and `scm/mononoke:git_server_max_packfile_size` read `0`, so every push is
  rejected.
- With a knob file, reading a knob that the file lacks, or holds with the
  other type, panics, and a panic aborts the process. `get_as::<T>` also
  panics when the value does not fit `T`.
- The file is polled once a second and reloaded when it changes, so an
  updated ConfigMap reaches running servers without a restart. A reload that
  drops a knob makes the next read of it panic.

So the file must hold every knob the binaries can read. Run the checker
whenever the source or the file changes; the image build runs it too.

```sh
# from eden/mononoke
python3 deploy/knobs/check_knobs.py \
    --baseline common/mononoke_macros/test_just_knobs/just_knobs.json
python3 -m unittest discover -s deploy/knobs      # the checker's own tests
```

`-v` also lists knobs whose type the source does not determine and knobs in
the file that nothing reads. `--oss-only` leaves out code compiled only into
Meta-internal builds. `--source DIR` (repeatable) scans other trees.

## What the checker covers

Every read goes through `justknobs::eval`, `get` or `get_as`; the checker
accounts for each such call in non-test code. At this commit that is 300
calls in 1999 files: 228 name a literal, 64 a constant, 2 a local bound to
literals, and 5 pass on a parameter of their own function (the three
functions of the `justknobs` facade, and two helpers whose 4 callers all
name a literal or a constant). One call takes a name the scan cannot
resolve: `common/observability/src/context.rs` evaluates the knobs named by
the observability config (`enabled_experiments_jk`). The generated config
leaves that list empty; `knob_review.json` records the review. Any
knob-shaped string literal that no call accounts for must be in the file as
well.

Not covered: a name assembled at run time other than through `format!`
with a knob-shaped literal, and knobs read by dependencies outside this
tree. The one dependency that reads knobs, rust-shed, was scanned at commit
`2377506` with `--source`: it reads none itself.

## The test fixture is not enough

`common/mononoke_macros/test_just_knobs/just_knobs.json` holds 330 knobs. The
source reads 252; five of them are missing from the fixture, and reading any
of them with the fixture loaded aborts the process:

| Knob | Read at | Reached when |
|---|---|---|
| `scm/mononoke:pushrebase_take_incoming_enabled` | `features/pushrebase/src/take_incoming.rs` | a repo configures take-incoming merge resolution |
| `scm/mononoke:resolve_unixname_from_employee_service_for_hook_bypass` | `repo_attributes/hook_manager/hook_manager/src/manager/bypass.rs` | a hook bypass group is checked and the commit author is not a member |
| `scm/mononoke:enable_split_member_mutation_lookup` | `servers/scs/scs_methods/src/methods/commit.rs` | an SCS request asks to follow split members |
| `scm/mononoke:p4_sync_enabled` | `jobs/p4_sync/src/sharded.rs` | the Perforce import job runs |
| `scm/mononoke:enable_detached_bookmark_notification_delivery` | `features/repo_update_logger/src/bookmark_logger/facebook.rs` | Meta-internal builds only |

## How the values were chosen

The fixture value is kept unless there is a reason below to change it: it is
the configuration the integration tests exercise. Every fixture knob is kept,
read or not, so the file stays a superset of the fixture (`--baseline`
enforces it).

### Added

All five are `false`: each turns on behaviour that needs a service this
deployment does not have, or a feature no generated repo config asks for.

### Changed

More changes, all to knobs that decide whether something is enforced, are
in the table under "Knobs that gate an access check".

| Knob | Fixture | Here | Why |
|---|---|---|---|
| `scm/mononoke:git_server_max_packfile_size` | 7516192768 | 2147483648 | The git server holds a pushed pack in memory, so the limit has to fit the pod's memory limit. Raise both together; import large histories with `gitimport` instead of a push. |
| `scm/mononoke:git_server_shutdown_grace_period_secs` | 1800 | 300 | How long the git server waits for requests in flight after SIGTERM. It must be shorter than the pod's `terminationGracePeriodSeconds`, or the kubelet kills the process first; the chart refuses to render otherwise. |
| `scm/mononoke:request_log_enabled` | false | true | Writes a line per request to stderr. Without a Scuba sink this is the only request log. |
| `scm/mononoke:retry_query_from_replica_with_consistency_check` | true | false | Routes some reads to a replica and checks freshness with a hybrid logical clock that stock MySQL does not return. |
| `scm/mononoke:read_bookmarks_from_xdb_replica` | true | false | Same: with one primary there is no replica to spare, and reading the primary keeps read-after-write. |
| `scm/mononoke:use_maybe_stale_freshness_for_bookmarks` | true | false | Same. |
| `scm/mononoke:commitcloud_history_gc_chunk_size` | 0 | 100 | The number of old workspace history rows deleted per update. `0` deletes none, so history grows without bound. |
| `scm/mononoke:sql_telemetry_sample_rate` | 1 | 100 | A 1-in-N rate. `1` builds a telemetry sample for every SQL query. |
| `scm/mononoke:sql_telemetry_error_sample_rate` | 10 | 1 | Failed queries are rare and each one matters. |
| `scm/mononoke:pushredirection_config_cache_ttl_secs` | 0 | 60 | How long a server caches a repo's push redirection row. With the in-process cache, `0` means until the server restarts. No repo of this deployment has such a row, and a missing row is not cached; 60 keeps the answer right if one is added. |
| `scm/mononoke:scs_override_repo_objects_count` | 0 | 1 | Above 0, the servers publish this number as every repository's file count instead of working it out. Working it out costs, per repository and server every minute, up to three bookmark reads, and after pushes to the main branch the derivation of content manifests for the new commits (5 to 12 object-store writes a commit), for a stat that no dashboard or rule here reads. |
| `scm/artillery:handle_http_requests_with_rctx` | true | false | Request tracing for a tracing backend that does not exist outside Meta. |
| `scm/mononoke:commitcloud_manager_access` | true | false | Workspace access comes from the workspace's ACL alone, with no employee directory behind it. Read only in Meta-internal builds. |
| `scm/mononoke:disable_git_symbolic_refs_caching` | false | true | Off, a server reads a repo's symbolic refs (`HEAD`) once, when it opens the repo, and serves that copy: the `HEAD` of a repo prepared while the servers run is not served until they restart. On, the refs are read from the database when asked for. The price is that read on requests that list refs; a repo added to a running deployment working at once was judged worth it. |

### Knobs that gate an access check

These knobs gate an access or enforcement decision. The list comes from a
pass over every knob the source reads. The file sets each to its enforcing
value and `knob_review.json` pins it there, so the checker fails on a file
that changes one. The last column says what holds with the value here.

| Knob | Fixture | Here | What holds with this value |
|---|---|---|---|
| `scm/mononoke:mononoke_enforce_draft_acl` | false | true | Pushing to Git, uploading draft commits and LFS objects, and moving scratch bookmarks require the `draft` or `write` action. |
| `scm/mononoke:edenapi_force_local_pushrebase`, `scs_force_local_pushrebase`, `wireproto_force_local_pushrebase` | false, true, false | true | A land is always performed by the server that received it. The rendered config configures no remote land service either. |
| `scm/mononoke:git_atomic_tag_mapping` | false | true | An annotated tag's target is recorded in the same transaction as the ref move. |
| `scm/mononoke:pushrebase_land_stack_validation` | 2 | 2 | A stack that fails validation is refused. |
| `scm/mononoke:git_server_enforce_diverted_push_acl` | false | true | A Git push that the server hands to the land service is refused when the pusher may not move the branch. |
| `scm/mononoke:create_commit_bypass_config_enforce` | false | true | Creating a commit through the service API with a bypass that the repo's service write restrictions do not allow is refused. |
| `scm/mononoke:reject_commit_cloud_writes_on_readonly_repos` | true | true | A read-only repo refuses draft commits. |
| `scm/mononoke:enforce_acl_file_protection_on_create` | true | true | Changing a path ACL file requires the access that file grants. |
| `scm/mononoke:fail_derivation_on_restricted_manifest_id_store_error` | false | true | Derivation fails when a restricted path cannot be recorded. Only reached by repos with restricted paths. |
| `scm/mononoke:block_hook_bypass_for_agents` | true | true | Automated agents are refused a hook bypass. |
| `scm/mononoke:check_hook_bypass_permission_group_with_client_identities` | true | false | A hook bypass group is checked against the commit author, not against the pusher's identities. |
| `scm/mononoke:resolve_unixname_from_employee_service_for_hook_bypass` | absent | false | A commit author is matched to a hook bypass group by membership alone, with no directory lookup. |
| `scm/mononoke:disable_hooks_on_plain_push`, `disable_running_hooks_in_pushredirected_repo` | false | false | Hooks run on plain pushes, and in a repo that pushes are redirected to. |
| `scm/mononoke:identity_forwarding_disable_forwarder_cat_filter` | false | false | A forwarding proxy's own credentials are kept out of the identities it forwards for a caller. |
| `scm/mononoke:commitcloud_manager_access` | true | false | Access to a workspace comes from its ACL alone. |
| `scm/mononoke:git_server_dynamic_repo_loading` | false | false | The Git server serves the repos it has loaded from the deployment's config; a request does not load one. |
| `scm/mononoke:resolve_unlisted_repos_by_name` | false | false | Only repos that the deployment lists are served. |
| `scm/mononoke:fail_closed_on_repo_config_parse_error` | false | true | A server refuses to start when a repo's config does not parse. Under Kubernetes that stops the rollout with the old pods still serving. |
| `scm/mononoke:git_block_indirect_unshallow_fetch` | false | true | A costly shape of shallow fetch is refused. |
| `scm/mononoke:git_server_enable_v1_protocol` | false | false | Git protocol version 2 is the only one served. |
| `scm/mononoke:request_log_enabled` | false | true | Every request is logged. |
| `scm/mononoke:scs_history_enforce_limit`, `scs_reject_tree_id_requests` | false | true | In the service API, which this deployment does not run: history requests are capped, and a request for a tree by its id is refused. |
| `scm/mononoke:scs_thriftcache_nocache_for_proxied_callers`, `scs_thriftcache_nocache_for_non_kcb_identities`, `diff_service_thriftcache_nocache_for_path_acls`, `enable_diff_service_path_acls` | true, false, true, true | true | In the service API and the diff service, which this deployment does not run: the response cache is bypassed in the cases the three `nocache` knobs name (proxied callers, non-`kcb` identities, path ACLs), and the diff service checks path ACLs. |
| `scm/mononoke:scs_restricted_paths_use_mock_api` | false | false | Restricted path queries are answered by the real implementation. |

Not changed, with the reason:

- `deny_original_hg_manifest` (false): on, it refuses plain manifests for
  every repo, which only repos with restricted paths need. The rendered
  config sets up no restricted paths, and this deployment was not tested
  with any.
- `scs_reject_repo_requests` (false): it turns the service API off for a
  repo. This deployment does not run the service API, and the chart has no
  Service for it.
- `mononoke_log_draft_acl_failures`, `enable_merge_identity_set_attributes`:
  no effect on what is allowed.
- `pushrebase_reject_noop_merge_commits`: a policy on merge commits.
- `slapi_rim_enforce`: read only by Meta-internal builds.

The pins hold for the file the servers load, not only for this one:
`render_config.py` applies them to the knob file of every bundle it renders
or validates, so a `knobs` override in the config input cannot turn a check
off either.

Access also depends on settings that are not knobs. `render_config.py`
refuses a bundle that gets one wrong: the control API on, a global or a
trusted-parties allowlist, a request dump table, a remote land service,
hooks bypassed, an ACL that grants `draft` to an identity without `write`
or names an action the servers do not check. The rendered config turns two
more checks on, and cannot be told otherwise: `enforce_lfs_acl_check` in
every repo's config, and `enforce_acl_check` in the LFS server's.

### Constraints

Besides the access checks above, `knob_review.json` lists values the type
check cannot catch and the checker enforces: `git_server_perf_log_sampling` must be at least 1 (0 stops
`git_server` from starting), the two SQL sampling rates must be at least 1,
`pushrebase_max_commits_per_request` and `git_server_max_packfile_size` must
be at least 1, `pushredirection_config_cache_ttl_secs` must be at least 1
(0 caches without expiry), and `hgmanifest_retirement_stage` must be 0, 1
or 2.

### Limits and timeouts kept, that an operator may want to tune

| Knob | Value | Meaning |
|---|---|---|
| `scm/mononoke:pushrebase_max_commits_per_request` | 100 | Commits accepted in one land request. |
| `scm/mononoke:pushrebase_max_merge_conflicts`, `pushrebase_max_merge_file_size` | 10, 10 MiB | Bounds for server-side merge resolution (off: `pushrebase_enable_merge_resolution` is `false`). |
| `scm/mononoke:git_generator_buffer_bytes`, `git_writer_buffer_bytes` | 100 MiB, 50 MiB | Per-request buffers of a git fetch. Size the git server's memory for the fetches it serves at once. |
| `scm/mononoke:bookmarks_cache_ttl_ms` | 0 | Lifetime of the cached list of publishing bookmarks. `0` keeps read-after-write across replicas, at one query per listing. |
| `scm/mononoke:config_reconcile_tick_interval_secs` | 60 | How often servers re-read repo config as a backstop to change notification. |
| `scm/mononoke:common_config_reload_splay_secs` | 0 | Window over which a server spreads repo rebuilds after shared config changes. Raise it if many repos share one preset. |
| `scm/mononoke:lazy_repo_idle_unload_secs` | 0 | Idle repos are never unloaded. |
| `scm/mononoke_timeouts:repo_client_*` | 180 s to 5 h | Legacy wire protocol timeouts. Current Sapling clients use the HTTP API instead. |

### Reviewed for performance

The servers were driven with this file through pushes, clones and fetches
by `git` and `sl`, on MySQL and an object store with latency added, on one
machine (`benchmarks/client_ops`). No value in it makes an operation serial or
switches an optimisation off, and none was changed. What the review looked
at:

| Knob | Value | Finding |
|---|---|---|
| `scm/mononoke:rendezvous_bonsai_git_mapping`, `rendezvous_bonsai_tag_mapping` | true | Concurrent single-row lookups are sent as one query. Keep. |
| `scm/mononoke:commit_graph_skip_stored_changesets`, `commit_graph_pull_optimizations`, `disable_commit_graph_prefetch` | true, true, false | The commit graph reads ancestors a few generations per query. Keep. |
| `scm/mononoke:case_conflicts_check_use_ccsm` | true | A push derives the case-conflict manifest of its commits: one or two blob writes a commit. Keep. |
| `scm/mononoke:mrl_local_batch_git_derivation` | true | Git data of a pushed stack is derived as one batch. Keep. |
| `scm/mononoke:derived_data_use_store_mapping_batch` | false | `true` writes the mapping rows of a derived batch in one statement instead of one a commit. Not measured; unchanged. |
| `scm/mononoke:derive_hg_augmented_manifest_with_hg_changeset`, `build_augmented_manifests_at_tree_upload` | true, true | `sl push` derives augmented manifests for the commits as uploaded and again as landed: about half of its time on remote storage without a cache. Their retirement stage decides whether they are needed; unchanged. |
| `scm/mononoke:disable_git_symbolic_refs_caching` | true | One query per ref listing. Keep: with the cache a new repository's `HEAD` was advertised tens of seconds late, and a shallow clone in that time checks nothing out. |
| `scm/mononoke:bookmarks_cache_ttl_ms` | 0 | One query per bookmark listing. Keep. |
| `scm/mononoke:warm_bookmark_cache_poll_interval_ms` | 1000 | Not read by open source builds. A server that keeps its own copy of the bookmarks polls every 5 s, and a push is then visible to fetches up to 5 s after it returns, unless the client sends the header `x-git-read-after-write-consistency: 1` with the push (`http.extraHeader`), which waits for the poll. The chart starts the servers without that copy (`common.bookmarkCacheWarming`), so they read bookmarks from the database and the knob has no part. |
| `scm/mononoke:virtually_sharded_blobstore_read_shard_timeout_ms` | 0 | Only read when a server runs with `--cachelib-shards` above 0, which makes reads of different blobs wait for each other. The chart leaves the flag at 0. |
| `scm/mononoke:git_generator_buffer_bytes`, `git_writer_buffer_bytes` | 100 MiB, 50 MiB | Memory a fetch may hold before it writes to the client. Lower both to trade fetch speed for memory on small pods. |
| `scm/mononoke:zstd_compression_level` | 0 | Only the legacy wire protocol. |

What does decide performance is outside this file: the cache flags, the
worker thread count and the object store's `num_concurrent_operations`
(100 requests in flight per blobstore and process). The chart sets the
first two per service (`cacheSizeGb`, `runtimeThreads`). The review ran the
servers with their own copy of the bookmarks; the chart's default reads
them from the database, which was not measured.

### Sampling rates

`*_sampling_rate`, `git_server_perf_log_sampling`,
`edenapi_unsampled_duration_threshold_ms` and
`health_check_scuba_log_*_sampling_rate` shape Scuba logging. An open-source
build writes Scuba samples only to a file given with `--scuba-log-file`, so
without that flag they have no effect. They are kept at the fixture values,
which log more than a busy deployment would want once a log file is set.

### Kept without an independent judgement

These choose between implementations or stage a migration. What state a new
deployment should start in is not established beyond "the integration tests
pass with the fixture value", so they are unchanged:

- Mercurial manifest retirement: `hgmanifest_retirement_stage`,
  `hgmanifest_read_from_augmented`, `*_augmented_manifest*`,
  `deny_original_hg_manifest`.
- Bookmark update log migration: every `scm/mononoke_bookmark_log_migration:*`.
- Pushrebase variants: `pushrebase_replay_from_fork_point`,
  `pushrebase_far_root_manifest_conflicts`,
  `pushrebase_range_diff_use_content_manifests`,
  `pushrebase_reject_noop_merge_commits`, `pushrebase_land_stack_validation`.
- Derived data: `derived_data_migration_configs`,
  `derived_data_use_store_mapping_batch`, `use_blame_v3`, `use_fastlog_v2`,
  `case_conflicts_check_use_ccsm`, `*_use_skeleton_manifest*_v2`.
- Git server: `http1_vectored_writes_enabled`. (`git_server_dynamic_repo_loading`
  and `git_server_enable_v1_protocol` are also at their fixture values, for
  the reasons in the table of access checks.)
- Restricted paths: `enabled_restricted_paths_access_logging`,
  `enforce_acl_file_protection_on_create`, `path_acls_*`,
  `use_acl_manifest_for_restricted_paths`.

`scm/metagit:mononoke_git_lfs` cannot be made right by a knob: both states
make the git server's LFS redirect answer with host names that exist only
inside Meta (`servers/git/git_server/src/service/lfs_redirect.rs`). Git LFS
clients have to be pointed at the LFS server with `lfs.url`.

### In the file but read by nothing in this tree

83 knobs (list them with `check_knobs.py -v`): mostly knobs of jobs and
services that are not open source. They cost nothing and keep the file a
superset of the fixture.
