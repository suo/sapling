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
use anyhow::bail;
use bookmarks::BookmarkCategory;
use bookmarks::BookmarkKind;
use bookmarks::BookmarkPagination;
use bookmarks::BookmarkPrefix;
use bookmarks::Bookmarks;
use bookmarks::BookmarksRef;
use bookmarks::Freshness;
use bulk_derivation::BulkDerivation;
use clap::Parser;
use context::CoreContext;
use futures::TryStreamExt;
use mononoke_app::MononokeApp;
use mononoke_app::args::RepoArgs;
use mononoke_types::ChangesetId;
use repo_derived_data::RepoDerivedData;
use repo_derived_data::RepoDerivedDataRef;
use repo_identity::RepoIdentity;

/// Check that every enabled derived data type is derived for every bookmark
///
/// Prints a line for each type the repo has enabled, and fails if the commit
/// of any bookmark lacks one. `derived-data derive --all-types
/// --all-bookmarks` derives what is missing.
#[derive(Parser)]
pub struct CommandArgs {
    #[clap(flatten)]
    repo: RepoArgs,
}

#[facet::container]
struct Repo {
    #[facet]
    repo_identity: RepoIdentity,
    #[facet]
    bookmarks: dyn Bookmarks,
    #[facet]
    repo_derived_data: RepoDerivedData,
}

/// The commits of the repo's bookmarks, and for each enabled derived data
/// type how many of them lack it.
async fn underived(
    ctx: &CoreContext,
    repo: &(impl BookmarksRef + RepoDerivedDataRef),
) -> Result<(usize, BTreeMap<&'static str, usize>)> {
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
    let heads: Vec<ChangesetId> = heads.into_iter().collect();
    let manager = repo.repo_derived_data().manager();
    let mut counts = BTreeMap::new();
    for derived_data_type in &manager.config().types {
        let pending = manager
            .pending(ctx, &heads, None, *derived_data_type)
            .await
            .with_context(|| format!("checking {}", derived_data_type.name()))?;
        counts.insert(derived_data_type.name(), pending.len());
    }
    Ok((heads.len(), counts))
}

pub async fn run(app: MononokeApp, args: CommandArgs) -> Result<()> {
    let ctx = app.new_basic_context();
    let repo: Repo = app
        .open_repo(&args.repo)
        .await
        .context("Failed to open repo")?;
    let (heads, counts) = underived(&ctx, &repo).await?;
    for (name, pending) in &counts {
        if *pending == 0 {
            println!("{name}: derived");
        } else {
            println!("{name}: not derived for {pending} of {heads} bookmark commits");
        }
    }
    let lacking = counts.values().filter(|pending| **pending > 0).count();
    if lacking > 0 {
        bail!(
            "{} lacks {lacking} of {} derived data types for some bookmark",
            repo.repo_identity.name(),
            counts.len(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;
    use mononoke_types::DerivableType;
    use test_repo_factory::TestRepoFactory;
    use tests_utils::BasicTestRepo;
    use tests_utils::CreateCommitContext;
    use tests_utils::bookmark;

    use super::*;

    #[mononoke::fbinit_test]
    async fn counts_bookmark_commits_that_lack_a_type(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let repo: BasicTestRepo = TestRepoFactory::new(fb)?.build().await?;
        let (heads, counts) = underived(&ctx, &repo).await?;
        assert_eq!(heads, 0);
        assert!(counts.contains_key("unodes"), "{counts:?}");
        assert!(counts.values().all(|pending| *pending == 0), "{counts:?}");

        let root = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("a", "a\n")
            .commit()
            .await?;
        let child = CreateCommitContext::new(&ctx, &repo, vec![root])
            .add_file("b", "b\n")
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

        let (heads, counts) = underived(&ctx, &repo).await?;
        assert_eq!(heads, 2, "bookmarks on one commit count once");
        assert_eq!(counts["unodes"], 1);
        assert_eq!(counts["fsnodes"], 0);

        let all: Vec<DerivableType> = manager.config().types.iter().copied().collect();
        manager
            .derive_bulk_locally(&ctx, &[child], None, &all, None, None)
            .await?;
        let (_, counts) = underived(&ctx, &repo).await?;
        assert!(counts.values().all(|pending| *pending == 0), "{counts:?}");
        Ok(())
    }
}
