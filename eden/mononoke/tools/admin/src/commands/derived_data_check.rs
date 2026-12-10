/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::collections::HashSet;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use basename_suffix_skeleton_manifest_v3::RootBssmV3DirectoryId;
use bookmarks::BookmarkCategory;
use bookmarks::BookmarkKind;
use bookmarks::BookmarkPagination;
use bookmarks::BookmarkPrefix;
use bookmarks::Bookmarks;
use bookmarks::BookmarksRef;
use bookmarks::Freshness;
use bulk_derivation::BulkDerivation;
use case_conflict_skeleton_manifest::RootCaseConflictSkeletonManifestId;
use changeset_info::ChangesetInfo;
use clap::Parser;
use commit_graph::CommitGraph;
use commit_graph::CommitGraphRef;
use content_manifest_derivation::RootContentManifestId;
use context::CoreContext;
use derived_data_manager::BonsaiDerivable;
use derived_data_manager::DerivedDataManager;
use fsnodes::RootFsnodeId;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use history_manifest::RootHistoryManifestDirectoryId;
use manifest::Manifest;
use manifest::ManifestOps;
use manifest::StoreLoadable;
use mononoke_app::MononokeApp;
use mononoke_app::args::RepoArgs;
use mononoke_types::ChangesetId;
use mononoke_types::DerivableType;
use repo_blobstore::RepoBlobstore;
use repo_blobstore::RepoBlobstoreRef;
use repo_derived_data::RepoDerivedData;
use repo_derived_data::RepoDerivedDataRef;
use repo_identity::RepoIdentity;
use skeleton_manifest::RootSkeletonManifestId;
use skeleton_manifest_v2::RootSkeletonManifestV2Id;
use unodes::RootUnodeManifestId;

/// Commits looked up at once.
const BATCH: usize = 1000;
/// Bookmark commits read at once.
const CONCURRENCY: usize = 50;

/// Check that every enabled derived data type is derived for every bookmark
///
/// Prints a line for each type the repo has enabled, and fails if the commit
/// of any bookmark lacks one. `derived-data derive --all-types
/// --all-bookmarks` derives what is missing.
///
/// That a type is recorded as derived does not mean its data can be read.
/// `--history` and `--read` look further, and fail on what they find
/// missing; `derived-data derive --rederive -T TYPE -i COMMIT` writes the
/// data of a commit again.
#[derive(Parser)]
pub struct CommandArgs {
    #[clap(flatten)]
    repo: RepoArgs,
    /// Also check that every type is recorded as derived for every ancestor
    /// of every bookmark
    #[clap(long)]
    history: bool,
    /// Also read what the types that hold a tree of directories derived for
    /// the commit of every bookmark: the root and what it lists
    #[clap(long)]
    read: bool,
    /// With `--read`, read every directory of those trees. Takes as long as
    /// listing every directory of every bookmark
    #[clap(long, requires = "read")]
    deep: bool,
}

#[facet::container]
struct Repo {
    #[facet]
    repo_identity: RepoIdentity,
    #[facet]
    bookmarks: dyn Bookmarks,
    #[facet]
    commit_graph: CommitGraph,
    #[facet]
    repo_blobstore: RepoBlobstore,
    #[facet]
    repo_derived_data: RepoDerivedData,
}

/// The commits of the repo's bookmarks.
async fn bookmark_commits(ctx: &CoreContext, repo: &impl BookmarksRef) -> Result<Vec<ChangesetId>> {
    let heads: HashSet<ChangesetId> = repo
        .bookmarks()
        .list(
            ctx.clone(),
            Freshness::MostRecent,
            &BookmarkPrefix::empty(),
            BookmarkCategory::ALL,
            BookmarkKind::ALL_PUBLISHING,
            &BookmarkPagination::FromStart,
            u64::MAX,
        )
        .map_ok(|(_bookmark, csid)| csid)
        .try_collect()
        .await
        .context("listing bookmarks")?;
    Ok(heads.into_iter().collect())
}

/// For each enabled derived data type, the commits among these that lack it.
async fn underived(
    ctx: &CoreContext,
    repo: &impl RepoDerivedDataRef,
    commits: &[ChangesetId],
) -> Result<BTreeMap<DerivableType, Vec<ChangesetId>>> {
    let manager = repo.repo_derived_data().manager();
    let mut lacking = BTreeMap::new();
    for derived_data_type in &manager.config().types {
        let mut pending = Vec::new();
        for batch in commits.chunks(BATCH) {
            pending.extend(
                manager
                    .pending(ctx, batch, None, *derived_data_type)
                    .await
                    .with_context(|| format!("checking {}", derived_data_type.name()))?,
            );
        }
        lacking.insert(*derived_data_type, pending);
    }
    Ok(lacking)
}

/// Every ancestor of these commits, themselves included.
async fn ancestors(
    ctx: &CoreContext,
    repo: &impl CommitGraphRef,
    heads: &[ChangesetId],
) -> Result<Vec<ChangesetId>> {
    repo.commit_graph()
        .ancestors_difference_stream(ctx, heads.to_vec(), vec![])
        .await?
        .try_collect()
        .await
}

type LeafOf<TreeId> =
    <<TreeId as StoreLoadable<RepoBlobstore>>::Value as Manifest<RepoBlobstore>>::Leaf;

/// Load a tree of directories: its root and what the root lists, or with
/// `deep` every directory.
async fn read_manifest<TreeId>(
    ctx: &CoreContext,
    blobstore: &RepoBlobstore,
    root_id: TreeId,
    deep: bool,
) -> Result<()>
where
    TreeId: StoreLoadable<RepoBlobstore> + Clone + Send + Sync + Eq + Unpin + 'static,
    <TreeId as StoreLoadable<RepoBlobstore>>::Value:
        Manifest<RepoBlobstore, TreeId = TreeId> + Send + Sync,
    LeafOf<TreeId>: Clone + Send + Eq + Unpin,
{
    if deep {
        root_id
            .list_all_entries(ctx.clone(), blobstore.clone())
            .try_for_each(|_| async { Ok(()) })
            .await
    } else {
        let root = root_id.load(ctx, blobstore).await?;
        root.list(ctx, blobstore)
            .await?
            .try_for_each(|_| async { Ok(()) })
            .await
    }
}

async fn fetch<Derivable: BonsaiDerivable>(
    ctx: &CoreContext,
    manager: &DerivedDataManager,
    csid: ChangesetId,
) -> Result<Derivable> {
    manager
        .fetch_derived::<Derivable>(ctx, csid, None)
        .await?
        .ok_or_else(|| anyhow!("not derived"))
}

/// Whether `read_derived` reads this type. The walker and the Git bundle
/// read the Mercurial and Git types and unodes; nothing here reads the
/// types that hold data per file, such as blame and fastlog.
fn is_read(derived_data_type: DerivableType) -> bool {
    matches!(
        derived_data_type,
        DerivableType::BssmV3
            | DerivableType::Ccsm
            | DerivableType::ChangesetInfo
            | DerivableType::ContentManifests
            | DerivableType::Fsnodes
            | DerivableType::HistoryManifests
            | DerivableType::SkeletonManifests
            | DerivableType::SkeletonManifestsV2
            | DerivableType::Unodes
    )
}

/// Read what the type derived for the commit from the blobstore.
async fn read_derived(
    ctx: &CoreContext,
    repo: &(impl RepoDerivedDataRef + RepoBlobstoreRef),
    derived_data_type: DerivableType,
    csid: ChangesetId,
    deep: bool,
) -> Result<()> {
    let manager = repo.repo_derived_data().manager();
    let blobstore = repo.repo_blobstore();
    match derived_data_type {
        DerivableType::BssmV3 => {
            let root = fetch::<RootBssmV3DirectoryId>(ctx, manager, csid)
                .await?
                .into_inner_id()
                .load(ctx, blobstore)
                .await?;
            read_manifest(ctx, blobstore, root, deep).await
        }
        DerivableType::Ccsm => {
            let root = fetch::<RootCaseConflictSkeletonManifestId>(ctx, manager, csid)
                .await?
                .into_inner_id()
                .load(ctx, blobstore)
                .await?;
            read_manifest(ctx, blobstore, root, deep).await
        }
        DerivableType::ChangesetInfo => {
            fetch::<ChangesetInfo>(ctx, manager, csid).await?;
            Ok(())
        }
        DerivableType::ContentManifests => {
            let root = fetch::<RootContentManifestId>(ctx, manager, csid)
                .await?
                .into_content_manifest_id();
            read_manifest(ctx, blobstore, root, deep).await
        }
        DerivableType::Fsnodes => {
            let root = fetch::<RootFsnodeId>(ctx, manager, csid)
                .await?
                .into_fsnode_id();
            read_manifest(ctx, blobstore, root, deep).await
        }
        DerivableType::HistoryManifests => {
            // Only the root: its entries are not directories of one commit.
            fetch::<RootHistoryManifestDirectoryId>(ctx, manager, csid)
                .await?
                .into_history_manifest_directory_id()
                .load(ctx, blobstore)
                .await?;
            Ok(())
        }
        DerivableType::SkeletonManifests => {
            let root = fetch::<RootSkeletonManifestId>(ctx, manager, csid)
                .await?
                .into_skeleton_manifest_id();
            read_manifest(ctx, blobstore, root, deep).await
        }
        DerivableType::SkeletonManifestsV2 => {
            let root = fetch::<RootSkeletonManifestV2Id>(ctx, manager, csid)
                .await?
                .into_inner_id()
                .load(ctx, blobstore)
                .await?;
            read_manifest(ctx, blobstore, root, deep).await
        }
        DerivableType::Unodes => {
            let root = *fetch::<RootUnodeManifestId>(ctx, manager, csid)
                .await?
                .manifest_unode_id();
            read_manifest(ctx, blobstore, root, deep).await
        }
        other => bail!("{} is not read by this check", other.name()),
    }
}

/// The commits among these for which the type's data cannot be read, each
/// with the reason.
async fn unreadable(
    ctx: &CoreContext,
    repo: &(impl RepoDerivedDataRef + RepoBlobstoreRef),
    derived_data_type: DerivableType,
    commits: &[ChangesetId],
    deep: bool,
) -> Vec<(ChangesetId, String)> {
    stream::iter(commits.iter().copied())
        .map(|csid| async move {
            read_derived(ctx, repo, derived_data_type, csid, deep)
                .await
                .err()
                .map(|err| (csid, format!("{err:#}")))
        })
        .buffer_unordered(CONCURRENCY)
        .filter_map(|failure| async move { failure })
        .collect()
        .await
}

pub async fn run(app: MononokeApp, args: CommandArgs) -> Result<()> {
    let ctx = app.new_basic_context();
    let repo: Repo = app
        .open_repo(&args.repo)
        .await
        .context("Failed to open repo")?;
    let heads = bookmark_commits(&ctx, &repo).await?;
    let lacking = underived(&ctx, &repo, &heads).await?;
    let mut problems = 0;
    for (derived_data_type, pending) in &lacking {
        let name = derived_data_type.name();
        if pending.is_empty() {
            println!("{name}: derived");
        } else {
            problems += 1;
            println!(
                "{name}: not derived for {} of {} bookmark commits",
                pending.len(),
                heads.len()
            );
        }
    }
    if args.history {
        let commits = ancestors(&ctx, &repo, &heads).await?;
        for (derived_data_type, pending) in underived(&ctx, &repo, &commits).await? {
            let name = derived_data_type.name();
            match pending.first() {
                None => println!("{name}: history: derived for all {} commits", commits.len()),
                Some(example) => {
                    problems += 1;
                    println!(
                        "{name}: history: not derived for {} of {} commits, such as {example}",
                        pending.len(),
                        commits.len()
                    );
                }
            }
        }
    }
    if args.read {
        let depth = if args.deep { ", every directory" } else { "" };
        for (derived_data_type, pending) in &lacking {
            let name = derived_data_type.name();
            if !is_read(*derived_data_type) {
                println!("{name}: read: not read by this check");
                continue;
            }
            let pending: HashSet<&ChangesetId> = pending.iter().collect();
            let derived: Vec<ChangesetId> = heads
                .iter()
                .filter(|csid| !pending.contains(csid))
                .copied()
                .collect();
            let failures = unreadable(&ctx, &repo, *derived_data_type, &derived, args.deep).await;
            match failures.first() {
                None => println!(
                    "{name}: read: ok for {} bookmark commits{depth}",
                    derived.len()
                ),
                Some((example, reason)) => {
                    problems += 1;
                    println!(
                        "{name}: read: FAILED for {} of {} bookmark commits, such as {example}: {reason}",
                        failures.len(),
                        derived.len()
                    );
                }
            }
        }
    }
    if problems > 0 {
        bail!(
            "{} has {problems} problems with its derived data",
            repo.repo_identity.name()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;
    use test_repo_factory::TestRepoFactory;
    use tests_utils::BasicTestRepo;
    use tests_utils::CreateCommitContext;
    use tests_utils::bookmark;

    use super::*;

    fn counts(
        lacking: &BTreeMap<DerivableType, Vec<ChangesetId>>,
    ) -> BTreeMap<&'static str, usize> {
        lacking
            .iter()
            .map(|(derived_data_type, pending)| (derived_data_type.name(), pending.len()))
            .collect()
    }

    #[mononoke::fbinit_test]
    async fn counts_bookmark_commits_that_lack_a_type(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let repo: BasicTestRepo = TestRepoFactory::new(fb)?.build().await?;
        let heads = bookmark_commits(&ctx, &repo).await?;
        assert_eq!(heads, vec![]);
        let lacking = counts(&underived(&ctx, &repo, &heads).await?);
        assert!(lacking.contains_key("unodes"), "{lacking:?}");
        assert!(lacking.values().all(|pending| *pending == 0), "{lacking:?}");

        let root = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("a", "a\n")
            .commit()
            .await?;
        let child = CreateCommitContext::new(&ctx, &repo, vec![root])
            .add_file("dir/b", "b\n")
            .commit()
            .await?;
        bookmark(&ctx, &repo, "main").set_to(child).await?;
        bookmark(&ctx, &repo, "also-main").set_to(child).await?;
        bookmark(&ctx, &repo, "old").set_to(root).await?;
        let manager = repo.repo_derived_data().manager();
        manager
            .derive_bulk_locally(&ctx, &[root], None, &[DerivableType::Unodes], None, None)
            .await?;
        manager
            .derive_bulk_locally(&ctx, &[child], None, &[DerivableType::Fsnodes], None, None)
            .await?;

        let heads = bookmark_commits(&ctx, &repo).await?;
        assert_eq!(heads.len(), 2, "bookmarks on one commit count once");
        let lacking = counts(&underived(&ctx, &repo, &heads).await?);
        assert_eq!(lacking["unodes"], 1);
        assert_eq!(lacking["fsnodes"], 0);
        // A commit whose data was never derived cannot be read.
        let failures = unreadable(&ctx, &repo, DerivableType::Unodes, &[child], false).await;
        assert_eq!(failures.len(), 1, "{failures:?}");

        let all: Vec<DerivableType> = manager.config().types.iter().copied().collect();
        manager
            .derive_bulk_locally(&ctx, &[child], None, &all, None, None)
            .await?;
        let lacking = counts(&underived(&ctx, &repo, &heads).await?);
        assert!(lacking.values().all(|pending| *pending == 0), "{lacking:?}");

        let commits = ancestors(&ctx, &repo, &heads).await?;
        assert_eq!(commits.len(), 2);
        let lacking = counts(&underived(&ctx, &repo, &commits).await?);
        assert!(lacking.values().all(|pending| *pending == 0), "{lacking:?}");

        let mut read = 0;
        for derived_data_type in all {
            if is_read(derived_data_type) {
                read += 1;
                for deep in [false, true] {
                    let failures = unreadable(&ctx, &repo, derived_data_type, &heads, deep).await;
                    assert_eq!(failures, vec![], "{}", derived_data_type.name());
                }
            }
        }
        assert!(read >= 3, "the test repo enables types this check reads");
        Ok(())
    }
}
