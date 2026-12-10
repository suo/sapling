/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Give repos that are present in the config what clients need besides
//! config before their first clone and push.

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;
use context::CoreContext;
use git_source_of_truth::GitSourceOfTruth;
use git_source_of_truth::GitSourceOfTruthConfig;
use git_symbolic_refs::GitSymbolicRefs;
use git_symbolic_refs::GitSymbolicRefsEntry;
use metaconfig_types::CommitIdentityScheme;
use metaconfig_types::RepoConfig;
use mononoke_app::MononokeApp;
use mononoke_app::args::MultiRepoArgs;
use mononoke_app::args::RepoArg;
use mononoke_types::RepositoryId;
use repo_identity::RepoIdentity;

use super::git_source_of_truth::current as current_source_of_truth;
use super::git_source_of_truth::set as set_source_of_truth;

const HEAD: &str = "HEAD";

/// Prepare repos that are present in the config for their first clients.
///
/// A Git repo gets a `HEAD` symbolic ref, which names the branch a clone
/// checks out, and Mononoke recorded as its source of truth, without which
/// the Git server refuses pushes. Repos of other kinds need nothing, unless
/// Git clients use them too (`--git`).
///
/// State that already exists is left as it is, so this can be run again,
/// and against repos that are in use.
#[derive(Parser)]
pub struct CommandArgs {
    #[clap(flatten)]
    repos: MultiRepoArgs,
    /// Bootstrap every enabled repo in the config
    #[clap(long, conflicts_with = "multirepos")]
    all_repos: bool,
    /// Prepare the repos for Git clients whatever their commit identity
    /// scheme is, as for a Sapling repo that the Git server serves too
    #[clap(long)]
    git: bool,
    /// The branch `HEAD` of a Git repo is made to point to
    #[clap(long, default_value = "main")]
    default_branch: String,
    /// Write nothing; fail if a repo lacks something
    #[clap(long)]
    check: bool,
    /// Replace a source-of-truth row that has a repo's name or id but
    /// belongs to another repo, as a deleted or renamed repo leaves behind
    #[clap(long, conflicts_with = "check")]
    replace_stale_rows: bool,
}

/// How to bootstrap a repo.
#[derive(Clone, Copy)]
struct Options<'a> {
    git: bool,
    default_branch: &'a str,
    check: bool,
    replace_stale_rows: bool,
}

#[facet::container]
struct Repo {
    #[facet]
    repo_identity: RepoIdentity,
    #[facet]
    repo_config: RepoConfig,
    #[facet]
    git_source_of_truth_config: dyn GitSourceOfTruthConfig,
    #[facet]
    git_symbolic_refs: dyn GitSymbolicRefs,
}

/// What a bootstrap found or did about one piece of a repo's state.
#[derive(Debug, Eq, PartialEq)]
enum Outcome {
    Present(String),
    Created(String),
    Missing,
}

impl Outcome {
    fn describe(&self) -> String {
        match self {
            Self::Present(value) => value.clone(),
            Self::Created(value) => format!("{value} (created)"),
            Self::Missing => "missing".to_owned(),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct GitBootstrap {
    head: Outcome,
    source_of_truth: Outcome,
}

impl GitBootstrap {
    fn is_complete(&self) -> bool {
        self.head != Outcome::Missing && self.source_of_truth != Outcome::Missing
    }
}

async fn bootstrap_git(
    ctx: &CoreContext,
    repo_id: RepositoryId,
    repo_name: &str,
    symrefs: &dyn GitSymbolicRefs,
    source_of_truth: &dyn GitSourceOfTruthConfig,
    options: Options<'_>,
) -> Result<GitBootstrap> {
    let Options {
        default_branch,
        check,
        replace_stale_rows,
        ..
    } = options;
    let head = match symrefs.get_ref_by_symref(ctx, HEAD.to_owned()).await? {
        Some(entry) => Outcome::Present(entry.ref_name_with_type()),
        None if check => Outcome::Missing,
        None => {
            let entry = GitSymbolicRefsEntry::new(
                HEAD.to_owned(),
                default_branch.to_owned(),
                "branch".to_owned(),
            )?;
            let target = entry.ref_name_with_type();
            symrefs
                .add_or_update_entries(ctx, vec![entry])
                .await
                .context("creating the HEAD symbolic ref")?;
            Outcome::Created(target)
        }
    };
    // Last, so a repo that accepts pushes has everything else.
    let current = current_source_of_truth(ctx, source_of_truth, repo_id, repo_name).await;
    let source_of_truth = match current {
        Ok(Some(state)) => Outcome::Present(state.to_string()),
        Ok(None) if check => Outcome::Missing,
        Err(stale) if !replace_stale_rows => return Err(stale),
        Ok(None) | Err(_) => {
            let target = GitSourceOfTruth::Mononoke;
            set_source_of_truth(
                ctx,
                source_of_truth,
                repo_id,
                repo_name,
                target,
                replace_stale_rows,
            )
            .await
            .context("recording the source of truth")?;
            Outcome::Created(target.to_string())
        }
    };
    Ok(GitBootstrap {
        head,
        source_of_truth,
    })
}

/// Bootstrap one repo. Returns whether it has everything it needs.
async fn bootstrap(
    ctx: &CoreContext,
    app: &MononokeApp,
    repo: &RepoArg,
    options: Options<'_>,
) -> Result<bool> {
    let repo: Repo = app.open_repo(repo).await.context("Failed to open repo")?;
    let repo_id = repo.repo_identity.id();
    let repo_name = repo.repo_identity.name();
    let scheme = &repo.repo_config.default_commit_identity_scheme;
    if *scheme != CommitIdentityScheme::GIT && !options.git {
        println!("{repo_name} (id {repo_id}): {scheme:?} repo, nothing to do");
        return Ok(true);
    }
    let done = bootstrap_git(
        ctx,
        repo_id,
        repo_name,
        repo.git_symbolic_refs.as_ref(),
        repo.git_source_of_truth_config.as_ref(),
        options,
    )
    .await?;
    println!(
        "{repo_name} (id {repo_id}): HEAD: {}, source of truth: {}",
        done.head.describe(),
        done.source_of_truth.describe(),
    );
    Ok(done.is_complete())
}

fn describe(repo: &RepoArg) -> String {
    match repo {
        RepoArg::Id(id) => format!("repo {id}"),
        RepoArg::Name(name) => name.clone(),
    }
}

pub async fn run(app: MononokeApp, args: CommandArgs) -> Result<()> {
    let ctx = app.new_basic_context();
    let default_branch = args
        .default_branch
        .strip_prefix("refs/heads/")
        .unwrap_or(&args.default_branch);
    if default_branch.is_empty() {
        bail!("--default-branch is empty");
    }
    let repos = if args.all_repos {
        let mut names = app.configs().enabled_repo_names();
        names.sort();
        names.into_iter().map(RepoArg::Name).collect()
    } else {
        args.repos.ids_or_names()?
    };
    if repos.is_empty() {
        bail!("no repo to bootstrap: name one with -R or pass --all-repos");
    }
    let options = Options {
        git: args.git,
        default_branch,
        check: args.check,
        replace_stale_rows: args.replace_stale_rows,
    };
    // One repo that fails must not keep the others from being bootstrapped.
    let mut failed = Vec::new();
    for repo in &repos {
        match bootstrap(&ctx, &app, repo, options).await {
            Ok(true) => {}
            Ok(false) => failed.push(format!("{} is not bootstrapped", describe(repo))),
            Err(err) => failed.push(format!("{}: {err:#}", describe(repo))),
        }
    }
    if !failed.is_empty() {
        bail!("{}", failed.join("\n"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fbinit::FacebookInit;
    use git_source_of_truth::SqlGitSourceOfTruthConfig;
    use git_source_of_truth::SqlGitSourceOfTruthConfigBuilder;
    use git_symbolic_refs::SqlGitSymbolicRefs;
    use git_symbolic_refs::SqlGitSymbolicRefsBuilder;
    use mononoke_macros::mononoke;
    use sql_construct::SqlConstruct;

    use super::*;

    const REPO: RepositoryId = RepositoryId::new(7);

    fn stores() -> (SqlGitSymbolicRefs, SqlGitSourceOfTruthConfig) {
        (
            SqlGitSymbolicRefsBuilder::with_sqlite_in_memory()
                .expect("symrefs")
                .build(REPO),
            SqlGitSourceOfTruthConfigBuilder::with_sqlite_in_memory()
                .expect("source of truth")
                .build(),
        )
    }

    fn options(default_branch: &str, check: bool) -> Options<'_> {
        Options {
            git: false,
            default_branch,
            check,
            replace_stale_rows: false,
        }
    }

    fn present(head: &str, source_of_truth: &str) -> GitBootstrap {
        GitBootstrap {
            head: Outcome::Present(head.to_owned()),
            source_of_truth: Outcome::Present(source_of_truth.to_owned()),
        }
    }

    #[mononoke::fbinit_test]
    async fn git_repo_is_bootstrapped_once(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (symrefs, sot) = stores();

        let checked =
            bootstrap_git(&ctx, REPO, "repo", &symrefs, &sot, options("main", true)).await?;
        assert_eq!(
            checked,
            GitBootstrap {
                head: Outcome::Missing,
                source_of_truth: Outcome::Missing,
            }
        );
        assert!(!checked.is_complete());
        assert_eq!(symrefs.list_all_symrefs(&ctx).await?, vec![]);
        assert_eq!(sot.get_any(&ctx).await?, vec![]);

        let done =
            bootstrap_git(&ctx, REPO, "repo", &symrefs, &sot, options("main", false)).await?;
        assert_eq!(
            done,
            GitBootstrap {
                head: Outcome::Created("refs/heads/main".to_owned()),
                source_of_truth: Outcome::Created("mononoke".to_owned()),
            }
        );
        assert!(done.is_complete());

        for check in [false, true] {
            let again =
                bootstrap_git(&ctx, REPO, "repo", &symrefs, &sot, options("trunk", check)).await?;
            assert_eq!(again, present("refs/heads/main", "mononoke"));
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn existing_state_is_left_alone(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (symrefs, sot) = stores();
        let head =
            GitSymbolicRefsEntry::new(HEAD.to_owned(), "trunk".to_owned(), "branch".to_owned())?;
        symrefs.add_or_update_entries(&ctx, vec![head]).await?;
        set_source_of_truth(&ctx, &sot, REPO, "repo", GitSourceOfTruth::Locked, false).await?;

        let done =
            bootstrap_git(&ctx, REPO, "repo", &symrefs, &sot, options("main", false)).await?;
        assert_eq!(done, present("refs/heads/trunk", "locked"));
        assert!(done.is_complete());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn another_repos_row_is_replaced_only_on_request(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (symrefs, sot) = stores();
        let other = RepositoryId::new(3);
        set_source_of_truth(&ctx, &sot, other, "repo", GitSourceOfTruth::Mononoke, false).await?;

        bootstrap_git(&ctx, REPO, "repo", &symrefs, &sot, options("main", false))
            .await
            .expect_err("the row belongs to another repo id");
        let rows = sot.get_any(&ctx).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repo_id, other);

        let replace = Options {
            replace_stale_rows: true,
            ..options("main", false)
        };
        let done = bootstrap_git(&ctx, REPO, "repo", &symrefs, &sot, replace).await?;
        assert_eq!(
            done.source_of_truth,
            Outcome::Created("mononoke".to_owned())
        );
        let rows = sot.get_any(&ctx).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repo_id, REPO);
        Ok(())
    }
}
