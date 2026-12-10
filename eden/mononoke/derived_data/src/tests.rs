/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Result;
use async_trait::async_trait;
use basename_suffix_skeleton_manifest_v3::RootBssmV3DirectoryId;
use blame::RootBlameV3;
use blobstore::Loadable;
use bonsai_hg_mapping::BonsaiHgMapping;
use bookmarks::Bookmarks;
use changeset_info::ChangesetInfo;
use commit_graph::CommitGraph;
use commit_graph::CommitGraphWriter;
use context::CoreContext;
use deleted_manifest::RootDeletedManifestV2Id;
use derived_data_manager::BonsaiDerivable;
use derived_data_manager::DerivedDataManager;
use fastlog::RootFastlogV2;
use fbinit::FacebookInit;
use filestore::FilestoreConfig;
use futures::FutureExt;
use history_manifest::RootHistoryManifestDirectoryId;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use maplit::hashmap;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use repo_blobstore::RepoBlobstore;
use repo_blobstore::RepoBlobstoreRef;
use repo_derived_data::RepoDerivedData;
use repo_derived_data::RepoDerivedDataRef;
use repo_identity::RepoIdentity;
use sql::rusqlite::Connection as SqliteConnection;
use sql::sqlite::SqliteCallbacks;
use sql::sqlite::SqliteQueryType;
use test_repo_factory::TestRepoFactory;
use tests_utils::CreateCommitContext;

#[facet::container]
struct TestRepo(
    dyn BonsaiHgMapping,
    dyn Bookmarks,
    CommitGraph,
    dyn CommitGraphWriter,
    RepoDerivedData,
    RepoBlobstore,
    FilestoreConfig,
    RepoIdentity,
);

#[derive(Debug)]
struct SqlWriteCounter(Arc<AtomicUsize>);

#[async_trait]
impl SqliteCallbacks for SqlWriteCounter {
    async fn query_start(&self, query_type: SqliteQueryType) -> Result<()> {
        if matches!(query_type, SqliteQueryType::Write) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

async fn check_mapping_batch<T: BonsaiDerivable + Eq>(
    ctx: &CoreContext,
    manager: &DerivedDataManager,
    csids: &[ChangesetId],
    writes: &AtomicUsize,
) -> Result<(HashMap<ChangesetId, T>, usize)> {
    let derivation_ctx = manager.derivation_context(None);
    let before = writes.load(Ordering::SeqCst);
    T::store_mapping_batch(ctx, &derivation_ctx, Vec::new()).await?;
    assert_eq!(writes.load(Ordering::SeqCst), before, "empty batch");

    manager
        .derive_exactly_batch::<T>(ctx, csids.to_vec(), None)
        .await?;
    let derivation_writes = writes.load(Ordering::SeqCst) - before;
    let mappings = manager
        .fetch_derived_batch::<T>(ctx, csids.to_vec(), None)
        .await?;
    assert_eq!(mappings.len(), csids.len(), "all mappings must be readable");

    let retry = mappings
        .iter()
        .cycle()
        .take(1001)
        .map(|(csid, mapping)| (*csid, mapping.clone()))
        .collect();
    let before = writes.load(Ordering::SeqCst);
    T::store_mapping_batch(ctx, &derivation_ctx, retry).await?;
    assert_eq!(
        writes.load(Ordering::SeqCst) - before,
        2,
        "{} should split 1,001 mappings into two SQL writes",
        T::NAME,
    );
    assert_eq!(
        manager
            .fetch_derived_batch::<T>(ctx, csids.to_vec(), None)
            .await?,
        mappings,
        "retrying the batch must preserve existing mappings",
    );
    Ok((mappings, derivation_writes))
}

async fn check_xdb_mapping_batches(fb: FacebookInit, batching_enabled: bool) -> Result<()> {
    with_just_knobs_async(
        JustKnobsInMemory::new(hashmap! {
            "scm/mononoke:derived_data_use_store_mapping_batch".to_owned() => KnobVal::Bool(batching_enabled),
        }),
        async {
            let ctx = CoreContext::test_mock(fb);
            let writes = Arc::new(AtomicUsize::new(0));
            let repo: TestRepo = TestRepoFactory::with_sqlite_connection_callbacks(
                fb,
                SqliteConnection::open_in_memory()?,
                SqliteConnection::open_in_memory()?,
                Some(Box::new(SqlWriteCounter(writes.clone()))),
            )?
            .build()
            .await?;

            let mut csids = Vec::new();
            for i in 0..20 {
                let parents = csids.last().copied().into_iter().collect::<Vec<_>>();
                let csid = CreateCommitContext::new(&ctx, &repo, parents)
                    .add_file("file", format!("revision {i}\n"))
                    .commit()
                    .await?;
                csids.push(csid);
            }

            let manager = repo.repo_derived_data().manager();
            let (history, history_writes) = check_mapping_batch::<RootHistoryManifestDirectoryId>(
                &ctx, manager, &csids, &writes,
            )
            .await?;
            let (blame, blame_writes) =
                check_mapping_batch::<RootBlameV3>(&ctx, manager, &csids, &writes).await?;
            let (fastlog, fastlog_writes) =
                check_mapping_batch::<RootFastlogV2>(&ctx, manager, &csids, &writes).await?;
            let expected_writes = if batching_enabled { 1 } else { csids.len() };
            for (name, actual_writes) in [
                (RootHistoryManifestDirectoryId::NAME, history_writes),
                (RootBlameV3::NAME, blame_writes),
                (RootFastlogV2::NAME, fastlog_writes),
            ] {
                assert_eq!(actual_writes, expected_writes, "{name} derivation batch");
            }
            for csid in csids {
                assert_eq!(blame[&csid].changeset_id(), csid);
                assert_eq!(blame[&csid].root_manifest(), history[&csid]);
                assert_eq!(fastlog[&csid].changeset_id(), csid);
                assert_eq!(fastlog[&csid].root_manifest(), history[&csid]);
            }
            Ok(())
        }
        .boxed(),
    )
    .await
}

#[mononoke::fbinit_test]
async fn test_xdb_mapping_batches(fb: FacebookInit) -> Result<()> {
    check_xdb_mapping_batches(fb, true).await
}

#[mononoke::fbinit_test]
async fn test_xdb_mapping_batches_disabled(fb: FacebookInit) -> Result<()> {
    check_xdb_mapping_batches(fb, false).await
}

/// Requests for every changeset of a stack, made at once, derive each
/// changeset once between them.
#[cfg(not(fbcode_build))]
#[mononoke::fbinit_test]
async fn test_concurrent_requests_derive_a_stack_once(fb: FacebookInit) -> Result<()> {
    with_just_knobs_async(
        JustKnobsInMemory::new(hashmap! {
            "scm/mononoke:derived_data_use_store_mapping_batch".to_owned() => KnobVal::Bool(true),
        }),
        async {
            let ctx = CoreContext::test_mock(fb);
            for newest_first in [true, false] {
                let writes = Arc::new(AtomicUsize::new(0));
                let repo: TestRepo = TestRepoFactory::with_sqlite_connection_callbacks(
                    fb,
                    SqliteConnection::open_in_memory()?,
                    SqliteConnection::open_in_memory()?,
                    Some(Box::new(SqlWriteCounter(writes.clone()))),
                )?
                .build()
                .await?;
                let mut csids = Vec::new();
                for i in 0..30 {
                    let parents = csids.last().copied().into_iter().collect::<Vec<_>>();
                    let csid = CreateCommitContext::new(&ctx, &repo, parents)
                        .add_file("file", format!("revision {i}\n"))
                        .commit()
                        .await?;
                    csids.push(csid);
                }
                let manager = repo.repo_derived_data().manager();
                let mut heads = csids.clone();
                if newest_first {
                    heads.reverse();
                }
                let before = writes.load(Ordering::SeqCst);
                let derived = futures::future::try_join_all(heads.into_iter().map(|csid| {
                    manager.derive_heads::<RootHistoryManifestDirectoryId>(
                        ctx.clone(),
                        vec![csid],
                        Some(10),
                        None,
                    )
                }))
                .await?;
                assert_eq!(derived.into_iter().sum::<u64>(), csids.len() as u64);
                // The first request derives for itself: the whole stack in three
                // batches, or the oldest changeset, leaving three batches to the
                // request that runs next.
                let expected = if newest_first { 3 } else { 4 };
                assert_eq!(writes.load(Ordering::SeqCst) - before, expected);
            }
            Ok(())
        }
        .boxed(),
    )
    .await
}

#[mononoke::fbinit_test]
async fn test_batch_checks_every_external_merge_parent(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    for parent_count in [2, 3] {
        for missing_parent in 0..parent_count {
            let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
            let mut parents = Vec::new();
            for index in 0..parent_count {
                parents.push(
                    CreateCommitContext::new_root(&ctx, &repo)
                        .add_file(format!("parent{index}").as_str(), "content")
                        .commit()
                        .await?,
                );
            }
            let merge = CreateCommitContext::new(&ctx, &repo, parents.clone())
                .commit()
                .await?;
            let manager = repo.repo_derived_data().manager();
            let available = parents
                .iter()
                .enumerate()
                .filter_map(|(index, csid)| (index != missing_parent).then_some(*csid))
                .collect();
            manager
                .derive_exactly_batch::<ChangesetInfo>(&ctx, available, None)
                .await?;

            // ChangesetInfo does not read parents itself, so this tests the manager.
            let error = manager
                .derive_exactly_batch::<ChangesetInfo>(&ctx, vec![merge], None)
                .await
                .expect_err("every external merge parent must already be derived");
            assert!(format!("{error:#}").contains(&parents[missing_parent].to_string()));
            assert!(
                manager
                    .fetch_derived::<ChangesetInfo>(&ctx, merge, None)
                    .await?
                    .is_none()
            );

            manager
                .derive_exactly_batch::<ChangesetInfo>(
                    &ctx,
                    vec![parents[missing_parent], merge],
                    None,
                )
                .await?;
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_batch_rejects_parent_after_child(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let first = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("first", "content")
        .commit()
        .await?;
    let second = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("second", "content")
        .commit()
        .await?;
    let merge = CreateCommitContext::new(&ctx, &repo, vec![first, second])
        .commit()
        .await?;
    let manager = repo.repo_derived_data().manager();
    manager
        .derive_exactly_batch::<ChangesetInfo>(&ctx, vec![first, second], None)
        .await?;

    for late_parent in [first, second] {
        let error = manager
            .derive_exactly_batch::<ChangesetInfo>(&ctx, vec![merge, late_parent], None)
            .await
            .expect_err("a persisted parent must still precede its child within a batch");
        assert!(format!("{error:#}").contains("batch not in topological order"));
    }
    manager
        .derive_exactly_batch::<ChangesetInfo>(&ctx, vec![first, second, merge], None)
        .await?;
    Ok(())
}

async fn create_merge_dag(ctx: &CoreContext, repo: &TestRepo) -> Result<Vec<ChangesetId>> {
    // A diamond at D, consecutive merges D -> F -> I, an octopus merge at I,
    // a linear child J, and a second head K sharing ancestry with J.
    let graph: &[(&str, &[usize])] = &[
        ("A", &[]),
        ("B", &[0]),
        ("C", &[0]),
        ("D", &[1, 2]),
        ("E", &[0]),
        ("F", &[3, 4]),
        ("G", &[0]),
        ("H", &[0]),
        ("I", &[5, 6, 7]),
        ("J", &[8]),
        ("K", &[1, 2]),
    ];
    let mut commits = Vec::new();
    for &(name, parents) in graph {
        let mut commit = CreateCommitContext::new(
            ctx,
            repo,
            parents
                .iter()
                .map(|&index| commits[index])
                .collect::<Vec<_>>(),
        )
        .add_file(name, name);
        if matches!(name, "D" | "F" | "I") {
            commit = commit.delete_file("A");
        }
        if name == "J" {
            commit = commit.delete_file("B");
        }
        commits.push(commit.commit().await?);
    }
    Ok(commits)
}

#[mononoke::fbinit_test]
async fn test_merge_batches_share_mapping_flushes(fb: FacebookInit) -> Result<()> {
    with_just_knobs_async(
        JustKnobsInMemory::new(hashmap! {
            "scm/mononoke:derived_data_use_store_mapping_batch".to_owned() => KnobVal::Bool(true),
        }),
        async {
            let ctx = CoreContext::test_mock(fb);
            for batch_size in [1, 2, 4, 20] {
                let writes = Arc::new(AtomicUsize::new(0));
                let repo: TestRepo = TestRepoFactory::with_sqlite_connection_callbacks(
                    fb,
                    SqliteConnection::open_in_memory()?,
                    SqliteConnection::open_in_memory()?,
                    Some(Box::new(SqlWriteCounter(writes.clone()))),
                )?
                .build()
                .await?;
                let commits = create_merge_dag(&ctx, &repo).await?;
                let manager = repo.repo_derived_data().manager();
                // Keep one parent outside the batch and share ancestry across heads.
                manager
                    .derive_exactly_batch::<RootHistoryManifestDirectoryId>(
                        &ctx,
                        vec![commits[0]],
                        None,
                    )
                    .await?;
                let heads = vec![commits[9], commits[10], commits[9]];
                let before = writes.load(Ordering::SeqCst);
                let count = manager
                    .derive_heads::<RootHistoryManifestDirectoryId>(
                        ctx.clone(),
                        heads.clone(),
                        Some(batch_size),
                        None,
                    )
                    .await?;
                assert_eq!(count, 10, "derive each underived commit exactly once");
                // HistoryManifest has no dependent types and writes its mappings
                // once per derivation batch, including the final partial batch.
                assert_eq!(
                    writes.load(Ordering::SeqCst) - before,
                    10_usize.div_ceil(batch_size as usize),
                    "batch size {batch_size}",
                );
                assert_eq!(
                    manager
                        .fetch_derived_batch::<RootHistoryManifestDirectoryId>(&ctx, commits, None,)
                        .await?
                        .len(),
                    11,
                );
                let before = writes.load(Ordering::SeqCst);
                assert_eq!(
                    manager
                        .derive_heads::<RootHistoryManifestDirectoryId>(
                            ctx.clone(),
                            heads,
                            Some(batch_size),
                            None,
                        )
                        .await?,
                    0,
                );
                assert_eq!(writes.load(Ordering::SeqCst), before, "no empty batches");
            }
            Ok(())
        }
        .boxed(),
    )
    .await
}

async fn check_merge_batch_results<T: BonsaiDerivable + Eq>(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let serial_repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let commits = create_merge_dag(&ctx, &serial_repo).await?;
    let serial = serial_repo.repo_derived_data().manager();
    serial
        .derive_heads::<T>(ctx.clone(), vec![commits[9], commits[10]], Some(1), None)
        .await?;
    let expected = serial
        .fetch_derived_batch::<T>(&ctx, commits.clone(), None)
        .await?;
    assert_eq!(expected.len(), commits.len());

    for batch_size in [2, 4, 20] {
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        assert_eq!(create_merge_dag(&ctx, &repo).await?, commits);
        let manager = repo.repo_derived_data().manager();
        assert_eq!(
            manager
                .derive_heads::<T>(
                    ctx.clone(),
                    vec![commits[9], commits[10]],
                    Some(batch_size),
                    None,
                )
                .await?,
            commits.len() as u64,
        );
        assert_eq!(
            manager
                .fetch_derived_batch::<T>(&ctx, commits.clone(), None)
                .await?,
            expected,
            "{} results with batch size {batch_size}",
            T::NAME,
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_merge_batch_history_results(fb: FacebookInit) -> Result<()> {
    check_merge_batch_results::<RootHistoryManifestDirectoryId>(fb).await
}

#[mononoke::fbinit_test]
async fn test_merge_batch_bssm_results(fb: FacebookInit) -> Result<()> {
    check_merge_batch_results::<RootBssmV3DirectoryId>(fb).await
}

#[mononoke::fbinit_test]
async fn test_merge_batch_deleted_manifest_results(fb: FacebookInit) -> Result<()> {
    check_merge_batch_results::<RootDeletedManifestV2Id>(fb).await
}

#[mononoke::fbinit_test]
async fn test_merge_batches_fill_derivation_gaps(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let commits = create_merge_dag(&ctx, &repo).await?;
    let manager = repo.repo_derived_data().manager();
    let derivation_ctx = manager.derivation_context(None);
    // Persist D while its parents B and C are underived. Include D as a head
    // so it is a derived frontier, exposing B and C as gap parents of K.
    let derived = commits[3].load(&ctx, repo.repo_blobstore()).await?;
    ChangesetInfo::new(commits[3], derived)
        .store_mapping(&ctx, &derivation_ctx, commits[3])
        .await?;
    assert_eq!(
        manager
            .fetch_derived_batch::<ChangesetInfo>(&ctx, commits.clone(), None)
            .await?
            .len(),
        1,
    );
    assert_eq!(
        manager
            .derive_heads::<ChangesetInfo>(
                ctx.clone(),
                vec![commits[3], commits[10]],
                Some(4),
                None,
            )
            .await?,
        4,
    );
    assert_eq!(
        manager
            .fetch_derived_batch::<ChangesetInfo>(
                &ctx,
                [0, 1, 2, 3, 10].map(|index| commits[index]).to_vec(),
                None,
            )
            .await?
            .len(),
        5,
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_merge_batches_reject_zero_size(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let error = repo
        .repo_derived_data()
        .manager()
        .derive_heads::<ChangesetInfo>(ctx, Vec::new(), Some(0), None)
        .await
        .expect_err("zero-sized batches cannot make progress");
    assert!(format!("{error:#}").contains("derivation batch size must be greater than zero"));
    Ok(())
}

/// Coalescing of concurrent local derivation requests.
#[cfg(not(fbcode_build))]
mod coalescing {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use anyhow::anyhow;
    use blobstore::Blobstore;
    use blobstore::BlobstoreBytes;
    use blobstore::BlobstoreGetData;
    use blobstore::OverwriteStatus;
    use blobstore::PutBehaviour;

    use super::*;

    /// In-memory blobstore. With `yields`, every operation yields once, so one
    /// poll of a future leaves it pending at its first blobstore call.
    #[derive(Debug, Default)]
    struct TestBlob {
        data: Mutex<HashMap<String, BlobstoreBytes>>,
        /// Reads fall through to this store; writes never reach it.
        base: Option<Arc<dyn Blobstore>>,
        /// Puts of keys containing this text fail, or panic.
        bad_key: Mutex<Option<String>>,
        /// Gets of keys containing this text fail.
        bad_get: Mutex<Option<String>>,
        /// Gets of keys containing this text never return.
        stuck_get: Mutex<Option<String>>,
        /// Only the first such get is stuck.
        stuck_once: AtomicBool,
        /// Held by every get that is stuck.
        stuck_gets: Arc<()>,
        /// Every put takes this long.
        put_delay: Mutex<Option<Duration>>,
        panics: AtomicBool,
        yields: bool,
    }

    impl std::fmt::Display for TestBlob {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "TestBlob")
        }
    }

    #[async_trait]
    impl Blobstore for TestBlob {
        async fn get<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: &'a str,
        ) -> Result<Option<BlobstoreGetData>> {
            if self.yields {
                tokio::task::yield_now().await;
            }
            let bad_get = self.bad_get.lock().unwrap().clone();
            if bad_get.is_some_and(|bad| key.contains(&bad)) {
                return Err(anyhow!("injected read failure for {key}"));
            }
            let stuck = {
                let mut stuck_get = self.stuck_get.lock().unwrap();
                let stuck = stuck_get.as_ref().is_some_and(|stuck| key.contains(stuck));
                if stuck && self.stuck_once.load(Ordering::SeqCst) {
                    *stuck_get = None;
                }
                stuck
            };
            if stuck {
                let _stuck = self.stuck_gets.clone();
                futures::future::pending::<()>().await;
            }
            let found = self.data.lock().unwrap().get(key).cloned();
            match (found, &self.base) {
                (Some(value), _) => Ok(Some(value.into())),
                (None, Some(base)) => base.get(ctx, key).await,
                (None, None) => Ok(None),
            }
        }

        async fn put_explicit<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
            _put_behaviour: PutBehaviour,
        ) -> Result<OverwriteStatus> {
            self.put_with_status(ctx, key, value).await
        }

        async fn put_with_status<'a>(
            &'a self,
            _ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
        ) -> Result<OverwriteStatus> {
            if self.yields {
                tokio::task::yield_now().await;
            }
            let put_delay = *self.put_delay.lock().unwrap();
            if let Some(put_delay) = put_delay {
                tokio::time::sleep(put_delay).await;
            }
            let bad_key = self.bad_key.lock().unwrap().clone();
            if bad_key.is_some_and(|bad| key.contains(&bad)) {
                if self.panics.load(Ordering::SeqCst) {
                    panic!("injected panic for {key}");
                }
                eprintln!("injecting failure for {key}");
                return Err(anyhow!("injected failure for {key}"));
            }
            self.data.lock().unwrap().insert(key, value);
            Ok(OverwriteStatus::NotChecked)
        }

        async fn unlink<'a>(&'a self, _ctx: &'a CoreContext, key: &'a str) -> Result<()> {
            self.data.lock().unwrap().remove(key);
            Ok(())
        }
    }

    async fn yielding_repo(fb: FacebookInit) -> Result<(TestRepo, Arc<TestBlob>)> {
        let blob = Arc::new(TestBlob {
            yields: true,
            ..Default::default()
        });
        let repo: TestRepo = TestRepoFactory::new(fb)?
            .with_blobstore(blob.clone())
            .build()
            .await?;
        Ok((repo, blob))
    }

    async fn stack(
        ctx: &CoreContext,
        repo: &TestRepo,
        parents: Vec<ChangesetId>,
        len: usize,
        tag: &str,
    ) -> Result<Vec<ChangesetId>> {
        let mut csids: Vec<ChangesetId> = Vec::new();
        for i in 0..len {
            let parents = match csids.last() {
                Some(last) => vec![*last],
                None => parents.clone(),
            };
            let csid = CreateCommitContext::new(ctx, repo, parents)
                .add_file(format!("{tag}/file").as_str(), format!("{tag} {i}\n"))
                .commit()
                .await?;
            csids.push(csid);
        }
        Ok(csids)
    }

    const WAIT: Duration = Duration::from_secs(60);

    /// A request that holds the type's turn and is not polled must not stop
    /// requests for unrelated changesets.
    #[mononoke::fbinit_test]
    async fn unpolled_request_does_not_block_others(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, _blob) = yielding_repo(fb).await?;
        let a = stack(&ctx, &repo, vec![], 3, "a").await?;
        let b = stack(&ctx, &repo, vec![], 3, "b").await?;
        let manager = repo.repo_derived_data().manager();

        let mut first =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![a[2]], None, None));
        assert!(futures::poll!(&mut first).is_pending());
        // `first` is now inside its derivation and is not polled again, as a
        // future in a `buffered` stream whose consumer is busy.
        let mut second =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![b[2]], None, None));
        let early = tokio::time::timeout(Duration::from_secs(5), &mut second).await;
        let blocked = early.is_err();
        println!("second request blocked for 5s while the first is unpolled: {blocked}");
        // Both finish once the first is polled again.
        first.await?;
        match early {
            Ok(result) => result?,
            Err(_) => tokio::time::timeout(WAIT, second).await??,
        };
        assert!(!blocked, "an unpolled request blocked an unrelated request");
        Ok(())
    }

    /// A derivation stuck in storage holds requests for other changesets a
    /// minute, and requests that come after that not at all.
    #[mononoke::fbinit_test]
    async fn stuck_derivation_releases_the_requests_behind_it(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, blob) = yielding_repo(fb).await?;
        let a = stack(&ctx, &repo, vec![], 3, "a").await?;
        let b = stack(&ctx, &repo, vec![], 3, "b").await?;
        let c = stack(&ctx, &repo, vec![], 3, "c").await?;
        *blob.stuck_get.lock().unwrap() = Some(format!("changeset.blake2.{}", a[1]));
        let manager = repo.repo_derived_data().manager();
        tokio::time::pause();
        let start = tokio::time::Instant::now();

        let mut stuck =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![a[2]], None, None));
        assert!(futures::poll!(&mut stuck).is_pending());
        // The clock only moves when nothing else can: by the request's own timer.
        let behind = manager
            .derive_heads::<ChangesetInfo>(ctx.clone(), vec![b[2]], None, None)
            .await?;
        assert_eq!(behind, 3);
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_secs(60) && waited < Duration::from_secs(61),
            "waited {waited:?}"
        );

        let later = manager
            .derive_heads::<ChangesetInfo>(ctx.clone(), vec![c[2]], None, None)
            .await?;
        assert_eq!(later, 3);
        assert!(start.elapsed() < Duration::from_secs(61));

        // The stuck request gives up on its batch, then meets the same
        // storage call again.
        assert!(
            tokio::time::timeout(Duration::from_secs(3600), &mut stuck)
                .await
                .is_err()
        );
        Ok(())
    }

    /// A request waits for a derivation of changesets it needs however long
    /// that takes, instead of repeating it. A request for other changesets
    /// stops waiting after a minute.
    #[mononoke::fbinit_test]
    async fn requests_wait_for_a_slow_derivation_of_what_they_need(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, blob) = yielding_repo(fb).await?;
        let a = stack(&ctx, &repo, vec![], 90, "a").await?;
        let b = stack(&ctx, &repo, vec![], 3, "b").await?;
        *blob.put_delay.lock().unwrap() = Some(Duration::from_secs(4));
        let manager = repo.repo_derived_data().manager();
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let timed = |head: ChangesetId| {
            let ctx = ctx.clone();
            async move {
                let count = manager
                    .derive_heads::<ChangesetInfo>(ctx, vec![head], Some(1), None)
                    .await?;
                anyhow::Ok((count, start.elapsed()))
            }
        };

        // One changeset every four seconds: over five minutes for 81, more
        // than a stalled derivation is given.
        let mut slow = Box::pin(timed(a[80]));
        assert!(futures::poll!(&mut slow).is_pending());
        let (slow, below, above, other) =
            futures::try_join!(slow, timed(a[79]), timed(a[89]), timed(b[2]))?;
        assert_eq!(slow.0, 81);
        assert!(slow.1 >= Duration::from_secs(324), "took {:?}", slow.1);
        // Both waited, and derived only what the slow request had not: giving
        // up would have meant deriving most of the stack again.
        assert!(below.1 >= slow.1 && above.1 >= slow.1);
        assert_eq!(below.0 + above.0, 9);
        assert_eq!(other.0, 3);
        assert!(
            other.1 >= Duration::from_secs(60) && other.1 < Duration::from_secs(80),
            "took {:?}",
            other.1
        );
        Ok(())
    }

    /// When a derivation has derived nothing for five minutes, the requests
    /// that waited for it to derive their changesets derive them.
    #[mononoke::fbinit_test]
    async fn stalled_derivation_releases_the_requests_it_derives_for(
        fb: FacebookInit,
    ) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, blob) = yielding_repo(fb).await?;
        let a = stack(&ctx, &repo, vec![], 3, "a").await?;
        // A call that hangs; the same call made again answers.
        *blob.stuck_get.lock().unwrap() = Some(format!("changeset.blake2.{}", a[1]));
        blob.stuck_once.store(true, Ordering::SeqCst);
        let manager = repo.repo_derived_data().manager();
        tokio::time::pause();
        let start = tokio::time::Instant::now();

        let mut stuck =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![a[2]], None, None));
        assert!(futures::poll!(&mut stuck).is_pending());
        let same = tokio::time::timeout(
            Duration::from_secs(3600),
            manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![a[1]], None, None),
        )
        .await??;
        assert_eq!(same, 2);
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_secs(300) && waited < Duration::from_secs(301),
            "waited {waited:?}"
        );
        // The request that was stuck gives up as well and finds the rest to do.
        assert_eq!(stuck.await?, 1);
        assert!(start.elapsed() < Duration::from_secs(301));
        Ok(())
    }

    /// A derivation whose requests are all gone is dropped with them, and
    /// with it what it holds: the manager must not keep its own derivations
    /// alive.
    #[mononoke::fbinit_test]
    async fn dropped_requests_drop_their_derivation(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, blob) = yielding_repo(fb).await?;
        let a = stack(&ctx, &repo, vec![], 3, "a").await?;
        *blob.stuck_get.lock().unwrap() = Some(format!("changeset.blake2.{}", a[1]));
        let manager = repo.repo_derived_data().manager();

        let mut first =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![a[2]], None, None));
        // Until the derivation is at the read that never returns.
        for _ in 0..100 {
            assert!(futures::poll!(&mut first).is_pending());
            tokio::task::yield_now().await;
            if Arc::strong_count(&blob.stuck_gets) == 2 {
                break;
            }
        }
        assert_eq!(Arc::strong_count(&blob.stuck_gets), 2);
        let mut second =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![a[1]], None, None));
        assert!(futures::poll!(&mut second).is_pending());
        // One request gone: the other still waits for the derivation.
        drop(first);
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(Arc::strong_count(&blob.stuck_gets), 2);
        drop(second);
        tokio::task::yield_now().await;
        assert_eq!(Arc::strong_count(&blob.stuck_gets), 1);
        Ok(())
    }

    /// Requests derived together are each told what was derived for them.
    #[mononoke::fbinit_test]
    async fn requests_derived_together_count_their_own_changesets(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, _blob) = yielding_repo(fb).await?;
        let roots = [
            stack(&ctx, &repo, vec![], 1, "x").await?[0],
            stack(&ctx, &repo, vec![], 1, "y").await?[0],
            stack(&ctx, &repo, vec![], 1, "z").await?[0],
        ];
        let s = stack(&ctx, &repo, vec![], 6, "s").await?;
        let other = stack(&ctx, &repo, vec![], 1, "other").await?;
        let manager = repo.repo_derived_data().manager();
        let derive = |head: ChangesetId| {
            manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![head], None, None)
        };

        // The requests queue behind one that is deriving, and are then
        // derived as one batch.
        let mut holder = Box::pin(derive(other[0]));
        assert!(futures::poll!(&mut holder).is_pending());
        let mut requests: Vec<_> = roots
            .iter()
            .chain([&s[1], &s[5]])
            .map(|head| Box::pin(derive(*head)))
            .collect();
        for request in &mut requests {
            assert!(futures::poll!(request).is_pending());
        }
        assert_eq!(holder.await?, 1);
        let counts = futures::future::try_join_all(requests).await?;
        // Unrelated changesets: one each, as when derived alone. In a stack
        // the first request also counts the changesets between the heads.
        assert_eq!(counts, vec![1 + 4, 1, 1, 1, 1]);
        Ok(())
    }

    /// A derivation whose requests are all gone holds nobody up.
    #[mononoke::fbinit_test]
    async fn abandoned_derivation_does_not_hold_later_requests(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, blob) = yielding_repo(fb).await?;
        let a = stack(&ctx, &repo, vec![], 3, "a").await?;
        let b = stack(&ctx, &repo, vec![], 3, "b").await?;
        *blob.stuck_get.lock().unwrap() = Some(format!("changeset.blake2.{}", a[1]));
        let manager = repo.repo_derived_data().manager();
        tokio::time::pause();
        let start = tokio::time::Instant::now();

        let mut stuck =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![a[2]], None, None));
        assert!(futures::poll!(&mut stuck).is_pending());
        drop(stuck);
        let later = manager
            .derive_heads::<ChangesetInfo>(ctx.clone(), vec![b[2]], None, None)
            .await?;
        assert_eq!(later, 3);
        assert_eq!(start.elapsed(), Duration::ZERO);
        Ok(())
    }

    /// A request must not be told its changeset is derived because a manager
    /// with another blobstore (an in-memory repo, a bubble) derived it there.
    #[mononoke::fbinit_test]
    async fn request_not_covered_by_a_manager_with_another_blobstore(
        fb: FacebookInit,
    ) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, _blob) = yielding_repo(fb).await?;
        let s = stack(&ctx, &repo, vec![], 2, "s").await?;
        let other = stack(&ctx, &repo, vec![], 1, "other").await?;
        let manager = repo.repo_derived_data().manager();
        let scratch_manager = manager.with_replaced_blobstore(
            RepoBlobstore::new_with_wrapped_inner_blobstore(repo.repo_blobstore().clone(), |inner| {
                Arc::new(TestBlob {
                    base: Some(inner),
                    yields: true,
                    ..Default::default()
                })
            }),
        );

        // One request holds the turn; two for the same changeset queue behind
        // it, the scratch one first.
        let mut holder = Box::pin(manager.derive_heads::<ChangesetInfo>(
            ctx.clone(),
            vec![other[0]],
            None,
            None,
        ));
        assert!(futures::poll!(&mut holder).is_pending());
        let mut scratch_request = Box::pin(scratch_manager.derive_heads::<ChangesetInfo>(
            ctx.clone(),
            vec![s[1]],
            None,
            None,
        ));
        assert!(futures::poll!(&mut scratch_request).is_pending());
        let mut request =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![s[1]], None, None));
        assert!(futures::poll!(&mut request).is_pending());

        holder.await?;
        let (scratch_count, count) = tokio::time::timeout(WAIT, async {
            futures::join!(scratch_request, request)
        })
        .await?;
        let (scratch_count, count) = (scratch_count?, count?);
        let derived = manager
            .fetch_derived::<ChangesetInfo>(&ctx, s[1], None)
            .await?;
        println!(
            "scratch manager derived {scratch_count}, repo manager derived {count}, \
             derived in the repo blobstore afterwards: {}",
            derived.is_some()
        );
        assert!(
            derived.is_some(),
            "derive_heads returned Ok({count}) but the changeset is not derived in the repo's blobstore"
        );
        Ok(())
    }

    /// A failing changeset fails its own request only, whichever request runs
    /// the merged batch.
    #[mononoke::fbinit_test]
    async fn failure_stays_with_its_request(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        for bad_first in [true, false] {
            let (repo, blob) = yielding_repo(fb).await?;
            let good = stack(&ctx, &repo, vec![], 4, "good").await?;
            let bad = stack(&ctx, &repo, vec![], 4, "bad").await?;
            let other = stack(&ctx, &repo, vec![], 1, "other").await?;
            // The changeset itself cannot be read, so nothing of its batch is written.
            *blob.bad_get.lock().unwrap() = Some(format!("changeset.blake2.{}", bad[1]));
            let manager = repo.repo_derived_data().manager();

            let mut holder = Box::pin(manager.derive_heads::<ChangesetInfo>(
                ctx.clone(),
                vec![other[0]],
                None,
                None,
            ));
            assert!(futures::poll!(&mut holder).is_pending());
            let mut good_request = Box::pin(manager.derive_heads::<ChangesetInfo>(
                ctx.clone(),
                vec![good[3]],
                None,
                None,
            ));
            let mut bad_request = Box::pin(manager.derive_heads::<ChangesetInfo>(
                ctx.clone(),
                vec![bad[3]],
                None,
                None,
            ));
            if bad_first {
                assert!(futures::poll!(&mut bad_request).is_pending());
                assert!(futures::poll!(&mut good_request).is_pending());
            } else {
                assert!(futures::poll!(&mut good_request).is_pending());
                assert!(futures::poll!(&mut bad_request).is_pending());
            }
            holder.await?;
            let (good_result, bad_result) = tokio::time::timeout(WAIT, async {
                futures::join!(good_request, bad_request)
            })
            .await?;
            println!(
                "bad_first={bad_first} good={:?} bad={:?}",
                good_result.as_ref().map_err(|e| e.to_string()),
                bad_result.as_ref().map_err(|e| e.to_string()),
            );
            assert!(bad_result.is_err());
            good_result.clone()?;
            for csid in &good {
                assert!(
                    manager
                        .fetch_derived::<ChangesetInfo>(&ctx, *csid, None)
                        .await?
                        .is_some()
                );
            }
            assert_eq!(good_result.clone()?, 4);
            assert!(
                manager
                    .fetch_derived::<ChangesetInfo>(&ctx, bad[3], None)
                    .await?
                    .is_none()
            );
        }
        Ok(())
    }

    /// Dropping the request that took over the others' changesets leaves the
    /// others to derive for themselves.
    #[mononoke::fbinit_test]
    async fn cancelled_runner_does_not_strand_waiters(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, _blob) = yielding_repo(fb).await?;
        let s = stack(&ctx, &repo, vec![], 6, "s").await?;
        let other = stack(&ctx, &repo, vec![], 1, "other").await?;
        let manager = repo.repo_derived_data().manager();

        let mut holder = Box::pin(manager.derive_heads::<ChangesetInfo>(
            ctx.clone(),
            vec![other[0]],
            None,
            None,
        ));
        assert!(futures::poll!(&mut holder).is_pending());
        let mut runner =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![s[5]], None, None));
        assert!(futures::poll!(&mut runner).is_pending());
        let mut waiter_same =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![s[5]], None, None));
        assert!(futures::poll!(&mut waiter_same).is_pending());
        let mut waiter_below =
            Box::pin(manager.derive_heads::<ChangesetInfo>(ctx.clone(), vec![s[2]], None, None));
        assert!(futures::poll!(&mut waiter_below).is_pending());

        holder.await?;
        // The runner takes the turn and the waiters' changesets, starts, and is dropped.
        for _ in 0..4 {
            assert!(futures::poll!(&mut runner).is_pending());
        }
        drop(runner);
        let (same, below) = tokio::time::timeout(WAIT, async {
            futures::join!(waiter_same, waiter_below)
        })
        .await?;
        println!("after cancel: same={same:?} below={below:?}");
        same?;
        below?;
        for csid in &s {
            assert!(
                manager
                    .fetch_derived::<ChangesetInfo>(&ctx, *csid, None)
                    .await?
                    .is_some()
            );
        }
        Ok(())
    }

    /// A panic in the request that runs the merged batch leaves the others
    /// to derive for themselves.
    #[mononoke::fbinit_test]
    async fn panicking_runner_does_not_strand_waiters(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (repo, blob) = yielding_repo(fb).await?;
        let good = stack(&ctx, &repo, vec![], 4, "good").await?;
        let bad = stack(&ctx, &repo, vec![], 2, "bad").await?;
        let other = stack(&ctx, &repo, vec![], 1, "other").await?;
        *blob.bad_key.lock().unwrap() = Some(bad[1].to_string());
        blob.panics.store(true, Ordering::SeqCst);
        let manager = repo.repo_derived_data().manager().clone();

        let mut holder = Box::pin(manager.derive_heads::<ChangesetInfo>(
            ctx.clone(),
            vec![other[0]],
            None,
            None,
        ));
        assert!(futures::poll!(&mut holder).is_pending());
        let runner = tokio::spawn({
            let manager = manager.clone();
            let ctx = ctx.clone();
            let head = bad[1];
            async move {
                mononoke::override_just_knobs();
                manager
                    .derive_heads::<ChangesetInfo>(ctx, vec![head], None, None)
                    .await
            }
        });
        // Let the spawned request queue up.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let mut waiter = Box::pin(manager.derive_heads::<ChangesetInfo>(
            ctx.clone(),
            vec![good[3]],
            None,
            None,
        ));
        assert!(futures::poll!(&mut waiter).is_pending());
        holder.await?;
        let runner_result = tokio::time::timeout(WAIT, runner).await?;
        println!(
            "runner panicked: {}",
            runner_result.as_ref().is_err_and(|e| e.is_panic())
        );
        let waited = tokio::time::timeout(WAIT, waiter).await?;
        println!("waiter after the panic: {waited:?}");
        waited?;
        // The panicking flush may have written some mappings of the batch and
        // not others, so only the requested head is certain.
        assert!(
            manager
                .fetch_derived::<ChangesetInfo>(&ctx, good[3], None)
                .await?
                .is_some()
        );
        Ok(())
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }
    }

    async fn stress_dag(ctx: &CoreContext, repo: &TestRepo) -> Result<Vec<ChangesetId>> {
        let base = stack(ctx, repo, vec![], 5, "base").await?;
        let b1 = stack(ctx, repo, vec![base[4]], 25, "b1").await?;
        let b2 = stack(ctx, repo, vec![base[4]], 25, "b2").await?;
        let b3 = stack(ctx, repo, vec![base[2]], 25, "b3").await?;
        let merged = stack(ctx, repo, vec![b1[24], b2[24]], 6, "merged").await?;
        let unrelated = stack(ctx, repo, vec![], 10, "unrelated").await?;
        Ok([base, b1, b2, b3, merged, unrelated].concat())
    }

    /// Many requests over overlapping stacks, from two managers that share
    /// storage (two server processes), some of them cancelled: nothing
    /// hangs, no request that ran to its end fails, and the derived data is
    /// what a serial derivation produces.
    #[mononoke::fbinit_test]
    fn stress(fb: FacebookInit) -> Result<()> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(8)
            .enable_all()
            .on_thread_start(mononoke::override_just_knobs)
            .build()?;
        runtime.block_on(async move {
            let ctx = CoreContext::test_mock(fb);

            let reference: TestRepo = test_repo_factory::build_empty(fb).await?;
            let commits = stress_dag(&ctx, &reference).await?;
            reference
                .repo_derived_data()
                .manager()
                .derive_heads::<RootHistoryManifestDirectoryId>(
                    ctx.clone(),
                    commits.clone(),
                    Some(1),
                    None,
                )
                .await?;
            let expected = reference
                .repo_derived_data()
                .manager()
                .fetch_derived_batch::<RootHistoryManifestDirectoryId>(&ctx, commits.clone(), None)
                .await?;
            assert_eq!(expected.len(), commits.len());

            let mut cancelled_total = 0;
            let mut completed_total = 0;
            for round in 0..8u64 {
                let blob = Arc::new(TestBlob {
                    yields: true,
                    ..Default::default()
                });
                let mut factory = TestRepoFactory::new(fb)?;
                factory.with_blobstore(blob.clone());
                // Two repo objects over the same storage: two processes.
                let repo1: TestRepo = factory.build().await?;
                let repo2: TestRepo = factory.build().await?;
                assert_eq!(stress_dag(&ctx, &repo1).await?, commits);
                let managers = [
                    repo1.repo_derived_data().manager().clone(),
                    repo2.repo_derived_data().manager().clone(),
                ];

                let mut rng = Rng(0x9E3779B97F4A7C15 ^ (round + 1));
                let mut tasks = Vec::new();
                for _ in 0..200 {
                    let manager = managers[rng.next(2) as usize].clone();
                    let heads: Vec<ChangesetId> = (0..1 + rng.next(3))
                        .map(|_| commits[rng.next(commits.len() as u64) as usize])
                        .collect();
                    let batch_size = [1, 3, 20][rng.next(3) as usize];
                    let delay = Duration::from_micros(rng.next(3000));
                    let cancel_after = (rng.next(10) < 3)
                        .then(|| Duration::from_micros(rng.next(4000)));
                    let ctx = ctx.clone();
                    let request_heads = heads.clone();
                    let handle = tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        manager
                            .derive_heads::<RootHistoryManifestDirectoryId>(
                                ctx,
                                request_heads,
                                Some(batch_size),
                                None,
                            )
                            .await
                    });
                    if let Some(cancel_after) = cancel_after {
                        let abort = handle.abort_handle();
                        tokio::spawn(async move {
                            tokio::time::sleep(delay + cancel_after).await;
                            abort.abort();
                        });
                    }
                    tasks.push(handle);
                }
                let run = async {
                    let mut completed = 0;
                    let mut cancelled = 0;
                    for handle in tasks {
                        match handle.await {
                            Ok(result) => {
                                result?;
                                completed += 1;
                            }
                            Err(error) if error.is_cancelled() => cancelled += 1,
                            Err(error) => return Err(anyhow!("request panicked: {error}")),
                        }
                    }
                    anyhow::Ok((completed, cancelled))
                };
                let (completed, cancelled) = tokio::time::timeout(Duration::from_secs(300), run)
                    .await
                    .map_err(|_| anyhow!("round {round} hung"))??;
                completed_total += completed;
                cancelled_total += cancelled;

                // Whatever was cancelled, a last request for everything succeeds.
                tokio::time::timeout(
                    Duration::from_secs(300),
                    managers[0].derive_heads::<RootHistoryManifestDirectoryId>(
                        ctx.clone(),
                        commits.clone(),
                        None,
                        None,
                    ),
                )
                .await
                .map_err(|_| anyhow!("round {round}: final request hung"))??;
                for manager in &managers {
                    let derived = manager
                        .fetch_derived_batch::<RootHistoryManifestDirectoryId>(
                            &ctx,
                            commits.clone(),
                            None,
                        )
                        .await?;
                    assert!(derived == expected, "round {round}: derived data differs");
                }
            }
            println!(
                "stress completed {completed_total} requests, cancelled {cancelled_total}"
            );
            Ok(())
        })
    }

    /// More heads than one lookup takes: every one of them is looked up.
    #[mononoke::fbinit_test]
    async fn heads_are_looked_up_in_chunks(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let s = stack(&ctx, &repo, vec![], 1100, "s").await?;
        let manager = repo.repo_derived_data().manager();
        let derive = |heads: Vec<ChangesetId>| {
            manager.derive_heads::<ChangesetInfo>(ctx.clone(), heads, None, None)
        };
        // Derived: some heads of each chunk.
        let some: Vec<ChangesetId> = s.iter().copied().step_by(7).collect();
        let last = some.len() * 7 - 6;
        assert_eq!(derive(some).await?, last as u64);
        assert_eq!(derive(s.clone()).await?, (s.len() - last) as u64);
        assert_eq!(derive(s.clone()).await?, 0);
        Ok(())
    }

    /// The lookup of the requested heads gives what one-by-one lookups give.
    #[mononoke::fbinit_test]
    async fn heads_lookup_inputs(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let s = stack(&ctx, &repo, vec![], 12, "s").await?;
        let manager = repo.repo_derived_data().manager();
        // Empty input.
        assert_eq!(
            manager
                .derive_heads::<RootHistoryManifestDirectoryId>(ctx.clone(), vec![], None, None)
                .await?,
            0
        );
        // Duplicates, and heads that are ancestors of other heads.
        let heads = vec![s[3], s[3], s[1], s[3], s[0]];
        assert_eq!(
            manager
                .derive_heads::<RootHistoryManifestDirectoryId>(ctx.clone(), heads, Some(2), None)
                .await?,
            4
        );
        // A mix of derived and underived heads, with duplicates.
        let heads = vec![s[7], s[2], s[7], s[3], s[11], s[0]];
        assert_eq!(
            manager
                .derive_heads::<RootHistoryManifestDirectoryId>(ctx.clone(), heads, Some(3), None)
                .await?,
            8
        );
        // All derived.
        assert_eq!(
            manager
                .derive_heads::<RootHistoryManifestDirectoryId>(ctx.clone(), s.clone(), None, None)
                .await?,
            0
        );
        let batch = manager
            .fetch_derived_batch::<RootHistoryManifestDirectoryId>(&ctx, s.clone(), None)
            .await?;
        for csid in &s {
            let single = manager
                .fetch_derived::<RootHistoryManifestDirectoryId>(&ctx, *csid, None)
                .await?;
            assert!(single.as_ref() == batch.get(csid));
            assert!(single.is_some());
        }
        Ok(())
    }
}
