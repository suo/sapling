/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Show and set the Git source of truth of a repo. The Git server accepts
//! pushes to a repo only while its source of truth is Mononoke.

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;
use context::CoreContext;
use git_source_of_truth::GitSourceOfTruth;
use git_source_of_truth::GitSourceOfTruthConfig;
use git_source_of_truth::GitSourceOfTruthConfigEntry;
use git_source_of_truth::RepositoryName;
use git_source_of_truth::Staleness;
use mononoke_app::MononokeApp;
use mononoke_app::args::RepoArgs;
use mononoke_types::RepositoryId;
use repo_identity::RepoIdentity;

/// Show and set the Git source of truth of a repo.
#[derive(Parser)]
pub struct CommandArgs {
    #[clap(flatten)]
    repo: RepoArgs,

    #[clap(subcommand)]
    subcommand: GitSourceOfTruthSubcommand,
}

#[derive(Subcommand)]
enum GitSourceOfTruthSubcommand {
    /// Show the source of truth of the repo
    Show,
    /// Set the source of truth of the repo
    Set(SetArgs),
    /// List the source of truth of every repo in the metadata database this repo uses
    List,
}

#[derive(Args)]
struct SetArgs {
    /// `mononoke` accepts Git pushes; the other states refuse them
    #[clap(value_enum)]
    source_of_truth: SourceOfTruthArg,
    /// Replace a row that has this repo's name or id but belongs to another
    /// repo, as a deleted or renamed repo leaves behind
    #[clap(long)]
    replace_stale_row: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum SourceOfTruthArg {
    /// Mononoke owns the refs
    Mononoke,
    /// Another Git server owns the refs and Mononoke mirrors it
    Metagit,
    /// Nothing may move the refs
    Locked,
}

impl From<SourceOfTruthArg> for GitSourceOfTruth {
    fn from(arg: SourceOfTruthArg) -> Self {
        match arg {
            SourceOfTruthArg::Mononoke => GitSourceOfTruth::Mononoke,
            SourceOfTruthArg::Metagit => GitSourceOfTruth::Metagit,
            SourceOfTruthArg::Locked => GitSourceOfTruth::Locked,
        }
    }
}

#[facet::container]
struct Repo {
    #[facet]
    repo_identity: RepoIdentity,
    #[facet]
    git_source_of_truth_config: dyn GitSourceOfTruthConfig,
}

/// The rows that concern a repo: its own (same name and id), and any row
/// that has its name or its id but not both.
struct Rows {
    own: Option<GitSourceOfTruthConfigEntry>,
    stale: Vec<GitSourceOfTruthConfigEntry>,
}

async fn rows(
    ctx: &CoreContext,
    config: &dyn GitSourceOfTruthConfig,
    repo_id: RepositoryId,
    repo_name: &str,
) -> Result<Rows> {
    let mut own = None;
    let mut stale = Vec::new();
    // The table has one row per Git repo, and no lookup by repo id.
    for entry in config.get_any(ctx).await? {
        match (entry.repo_id == repo_id, entry.repo_name.0 == repo_name) {
            (true, true) => own = Some(entry),
            (false, false) => {}
            _ => stale.push(entry),
        }
    }
    Ok(Rows { own, stale })
}

fn describe_stale(stale: &[GitSourceOfTruthConfigEntry]) -> String {
    stale
        .iter()
        .map(|entry| format!("{} (id {})", entry.repo_name, entry.repo_id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rows that have the repo's name or id but belong to another repo, as
/// a deleted or renamed repo leaves behind.
pub(crate) async fn stale_rows(
    ctx: &CoreContext,
    config: &dyn GitSourceOfTruthConfig,
    repo_id: RepositoryId,
    repo_name: &str,
) -> Result<Vec<GitSourceOfTruthConfigEntry>> {
    Ok(rows(ctx, config, repo_id, repo_name).await?.stale)
}

/// The source of truth recorded for the repo, if any. Fails when a row has
/// the repo's name or id but belongs to another repo.
pub(crate) async fn current(
    ctx: &CoreContext,
    config: &dyn GitSourceOfTruthConfig,
    repo_id: RepositoryId,
    repo_name: &str,
) -> Result<Option<GitSourceOfTruth>> {
    let Rows { own, stale } = rows(ctx, config, repo_id, repo_name).await?;
    if !stale.is_empty() {
        bail!(
            "the source of truth table has {} where {repo_name} (id {repo_id}) is expected",
            describe_stale(&stale),
        );
    }
    Ok(own.map(|entry| entry.source_of_truth))
}

/// Record `target` as the repo's source of truth and return the previous
/// one. A row with the repo's name or id that belongs to another repo is an
/// error unless `replace_stale_row` is set, which removes it first.
pub(crate) async fn set(
    ctx: &CoreContext,
    config: &dyn GitSourceOfTruthConfig,
    repo_id: RepositoryId,
    repo_name: &str,
    target: GitSourceOfTruth,
    replace_stale_row: bool,
) -> Result<Option<GitSourceOfTruth>> {
    let Rows { own, stale } = rows(ctx, config, repo_id, repo_name).await?;
    if !stale.is_empty() {
        if !replace_stale_row {
            bail!(
                "the source of truth table has {} where {repo_name} (id {repo_id}) is expected; \
                 pass --replace-stale-row to replace it",
                describe_stale(&stale),
            );
        }
        for entry in stale {
            // The store deletes only reserved rows, and only the row it is
            // shown: one that changed in between stays.
            config
                .update_source_of_truth_by_repo_names(
                    ctx,
                    GitSourceOfTruth::Reserved,
                    std::slice::from_ref(&entry.repo_name),
                )
                .await
                .context("reserving the stale row")?;
            let deleted = config
                .delete_reserved_row(ctx, entry.id, entry.mutation_id)
                .await
                .context("deleting the stale row")?;
            if deleted != 1 {
                bail!(
                    "the row of {} (id {}) changed while it was being replaced; run again",
                    entry.repo_name,
                    entry.repo_id,
                );
            }
        }
    }
    let name = RepositoryName(repo_name.to_owned());
    let previous = own.map(|entry| entry.source_of_truth);
    match previous {
        Some(previous) if previous == target => return Ok(Some(previous)),
        Some(_) => {
            config
                .update_source_of_truth_by_repo_names(ctx, target, std::slice::from_ref(&name))
                .await?
        }
        None => {
            // An insert, not an upsert: a row that appeared since the read
            // above is someone else's decision and must not be overwritten.
            config
                .insert_repos(ctx, &[(repo_id, name.clone(), target, None)])
                .await
                .with_context(|| {
                    format!("{repo_name} (id {repo_id}) got a row in the meantime; run again")
                })?
        }
    }
    // A write that matched no row, or another row, reports no error.
    let stored = config
        .get_by_repo_name(ctx, &name, Staleness::MostRecent)
        .await?;
    match stored {
        Some(entry) if entry.repo_id == repo_id && entry.source_of_truth == target => Ok(previous),
        stored => bail!(
            "the source of truth of {repo_name} (id {repo_id}) did not change to {target}: \
             the table has {stored:?}"
        ),
    }
}

fn describe(state: Option<GitSourceOfTruth>) -> String {
    state.map_or_else(|| "not set".to_owned(), |state| state.to_string())
}

pub async fn run(app: MononokeApp, args: CommandArgs) -> Result<()> {
    let ctx = app.new_basic_context();
    let repo: Repo = app
        .open_repo(&args.repo)
        .await
        .context("Failed to open repo")?;
    let repo_id = repo.repo_identity.id();
    let repo_name = repo.repo_identity.name();
    let config = repo.git_source_of_truth_config.as_ref();
    match args.subcommand {
        GitSourceOfTruthSubcommand::Show => {
            let state = current(&ctx, config, repo_id, repo_name).await?;
            println!("{repo_name} (id {repo_id}): {}", describe(state));
        }
        GitSourceOfTruthSubcommand::Set(set_args) => {
            let target = set_args.source_of_truth.into();
            if set_args.replace_stale_row {
                for entry in stale_rows(&ctx, config, repo_id, repo_name).await? {
                    println!(
                        "replacing the row of {} (id {}), which was {}",
                        entry.repo_name, entry.repo_id, entry.source_of_truth
                    );
                }
            }
            let previous = set(
                &ctx,
                config,
                repo_id,
                repo_name,
                target,
                set_args.replace_stale_row,
            )
            .await?;
            if previous == Some(target) {
                println!("{repo_name} (id {repo_id}): already {target}");
            } else {
                println!(
                    "{repo_name} (id {repo_id}): {} -> {target}",
                    describe(previous)
                );
            }
        }
        GitSourceOfTruthSubcommand::List => {
            let mut entries = config.get_any(&ctx).await?;
            entries.sort_by_key(|entry| entry.repo_id);
            for entry in entries {
                println!(
                    "{} (id {}): {}",
                    entry.repo_name, entry.repo_id, entry.source_of_truth
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fbinit::FacebookInit;
    use git_source_of_truth::SqlGitSourceOfTruthConfigBuilder;
    use mononoke_macros::mononoke;
    use sql_construct::SqlConstruct;

    use super::*;

    const REPO: RepositoryId = RepositoryId::new(7);

    fn store() -> impl GitSourceOfTruthConfig {
        SqlGitSourceOfTruthConfigBuilder::with_sqlite_in_memory()
            .expect("in-memory store")
            .build()
    }

    #[mononoke::fbinit_test]
    async fn set_creates_updates_and_is_idempotent(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let store = store();
        assert_eq!(current(&ctx, &store, REPO, "repo").await?, None);

        let mononoke = GitSourceOfTruth::Mononoke;
        let locked = GitSourceOfTruth::Locked;
        assert_eq!(
            set(&ctx, &store, REPO, "repo", mononoke, false).await?,
            None
        );
        assert_eq!(current(&ctx, &store, REPO, "repo").await?, Some(mononoke));
        assert_eq!(
            set(&ctx, &store, REPO, "repo", mononoke, false).await?,
            Some(mononoke)
        );
        assert_eq!(
            set(&ctx, &store, REPO, "repo", locked, false).await?,
            Some(mononoke)
        );
        assert_eq!(current(&ctx, &store, REPO, "repo").await?, Some(locked));
        assert_eq!(store.get_any(&ctx).await?.len(), 1);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn other_repos_are_left_alone(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let store = store();
        let other = RepositoryId::new(8);
        set(
            &ctx,
            &store,
            other,
            "other",
            GitSourceOfTruth::Locked,
            false,
        )
        .await?;
        set(&ctx, &store, REPO, "repo", GitSourceOfTruth::Mononoke, true).await?;
        assert_eq!(
            current(&ctx, &store, other, "other").await?,
            Some(GitSourceOfTruth::Locked)
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn stale_rows_are_refused_unless_replaced(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let mononoke = GitSourceOfTruth::Mononoke;
        // A row with the repo's name and another id, then one with its id
        // and another name.
        for (stale_id, stale_name) in [(RepositoryId::new(3), "repo"), (REPO, "old-name")] {
            let store = store();
            set(&ctx, &store, stale_id, stale_name, mononoke, false).await?;

            let err = current(&ctx, &store, REPO, "repo")
                .await
                .expect_err("stale row");
            assert!(err.to_string().contains(stale_name), "{err:#}");
            let err = set(&ctx, &store, REPO, "repo", mononoke, false)
                .await
                .expect_err("stale row");
            assert!(err.to_string().contains("--replace-stale-row"), "{err:#}");

            assert_eq!(set(&ctx, &store, REPO, "repo", mononoke, true).await?, None);
            assert_eq!(current(&ctx, &store, REPO, "repo").await?, Some(mononoke));
            let entries = store.get_any(&ctx).await?;
            assert_eq!(entries.len(), 1, "{entries:?}");
        }
        Ok(())
    }
}
