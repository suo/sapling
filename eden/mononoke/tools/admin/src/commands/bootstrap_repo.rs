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
use bookmarks::BookmarkKey;
use bookmarks::Bookmarks;
use bookmarks::Freshness;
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
use super::git_source_of_truth::stale_rows as stale_source_of_truth_rows;

const HEAD: &str = "HEAD";
/// Git servers keep the symbolic refs of a repo they loaded unless this is on.
const SYMREF_CACHE_KNOB: &str = "scm/mononoke:disable_git_symbolic_refs_caching";

/// Prepare repos that are present in the config for their first clients.
///
/// A Git repo gets a `HEAD` symbolic ref, which names the branch a clone
/// checks out, and Mononoke recorded as its source of truth, without which
/// the Git server refuses pushes. Repos of other kinds need nothing, unless
/// Git clients use them too (`--git`).
///
/// State that already exists is left as it is, so this can be run again,
/// and against repos that are in use. A repo of another kind that already
/// has some of this state is treated as a Git repo.
///
/// A Git server that loaded a repo before its `HEAD` was created or changed
/// keeps serving the old one until it restarts, unless the JustKnob
/// `scm/mononoke:disable_git_symbolic_refs_caching` is true.
/// `--git-server-url` checks what a server serves.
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
    /// belongs to another repo, as a deleted or renamed repo leaves behind.
    /// Only a row that says `mononoke` is replaced: one that closed its
    /// data to pushes is left for `git-source-of-truth set` to decide
    #[clap(long, conflicts_with = "check")]
    replace_stale_rows: bool,
    /// Also ask a Git server which `HEAD` it serves for each repo, and fail
    /// if it is not the stored one. The URL of a repo is this one followed
    /// by `/NAME.git`, or this one with `{repo}` replaced by the name
    #[clap(long, value_name = "URL")]
    git_server_url: Option<String>,
    /// The git client that asks the Git server
    #[clap(long, default_value = "git", requires = "git_server_url")]
    git_command_path: String,
}

/// How to bootstrap a repo.
#[derive(Clone, Copy)]
struct Options<'a> {
    git: bool,
    default_branch: &'a str,
    check: bool,
    replace_stale_rows: bool,
    git_server_url: Option<&'a str>,
    git_command: &'a str,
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
    #[facet]
    bookmarks: dyn Bookmarks,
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
    if replace_stale_rows {
        let stale = stale_source_of_truth_rows(ctx, source_of_truth, repo_id, repo_name).await?;
        let closed = stale
            .iter()
            .find(|entry| entry.source_of_truth != GitSourceOfTruth::Mononoke);
        if let Some(entry) = closed {
            bail!(
                "the source of truth table has {} (id {}), which is {}, where {repo_name} \
                 (id {repo_id}) is expected. That row closed its data to pushes, so it is not \
                 replaced; to do so, choose the state with `git-source-of-truth -R {repo_name} \
                 set <STATE> --replace-stale-row`",
                entry.repo_name,
                entry.repo_id,
                entry.source_of_truth,
            );
        }
    }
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

/// What `git ls-remote --symref URL HEAD REF` printed: the ref `HEAD` is
/// served as a symbolic ref to, and whether `REF` is served.
fn parse_served_head(ls_remote: &str, stored: &str) -> (Option<String>, bool) {
    let mut served = None;
    let mut stored_is_served = false;
    for line in ls_remote.lines() {
        match line.split_once('\t') {
            Some((target, "HEAD")) => {
                if let Some(target) = target.strip_prefix("ref: ") {
                    served = Some(target.to_owned());
                }
            }
            Some((_, name)) => stored_is_served |= name == stored,
            None => {}
        }
    }
    (served, stored_is_served)
}

/// Why the `HEAD` a Git server serves for the repo is not the stored one,
/// if it is not.
async fn served_head_problem(
    options: Options<'_>,
    base_url: &str,
    repo_name: &str,
    stored: &str,
    stored_exists: bool,
) -> Result<Option<String>> {
    let url = if base_url.contains("{repo}") {
        base_url.replace("{repo}", repo_name)
    } else {
        format!("{}/{repo_name}.git", base_url.trim_end_matches('/'))
    };
    let output = tokio::process::Command::new(options.git_command)
        .args(["ls-remote", "--symref", &url, HEAD, stored])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .with_context(|| format!("running {} ls-remote", options.git_command))?;
    if !output.status.success() {
        bail!(
            "asking {url} for its HEAD failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let (served, stored_is_served) =
        parse_served_head(&String::from_utf8_lossy(&output.stdout), stored);
    if served.as_deref() == Some(stored) {
        return Ok(None);
    }
    if !stored_is_served {
        if stored_exists {
            return Ok(Some(format!(
                "{url} does not serve {stored} yet, which the repo has: Git servers take a \
                 moment to see refs that other tools wrote. Run this again"
            )));
        }
        // A server shows no HEAD at all while the branch it names is missing.
        println!(
            "{repo_name}: there is no {stored} yet, so {url} cannot show which HEAD it serves"
        );
        return Ok(None);
    }
    Ok(Some(format!(
        "{url} serves HEAD as {}, the repo has {stored}: the Git servers loaded the repo before \
         its HEAD changed. Restart them, or set the JustKnob {SYMREF_CACHE_KNOB} to true",
        served.as_deref().unwrap_or("no symbolic ref"),
    )))
}

/// Bootstrap one repo. Returns what it still lacks, if anything.
async fn bootstrap(
    ctx: &CoreContext,
    app: &MononokeApp,
    repo: &RepoArg,
    options: Options<'_>,
) -> Result<Option<String>> {
    let repo: Repo = app.open_repo(repo).await.context("Failed to open repo")?;
    let repo_id = repo.repo_identity.id();
    let repo_name = repo.repo_identity.name();
    let symrefs = repo.git_symbolic_refs.as_ref();
    let source_of_truth = repo.git_source_of_truth_config.as_ref();
    let scheme = &repo.repo_config.default_commit_identity_scheme;
    if *scheme != CommitIdentityScheme::GIT && !options.git {
        // A repo that was prepared for Git clients has to stay complete.
        let has_head = symrefs
            .get_ref_by_symref(ctx, HEAD.to_owned())
            .await?
            .is_some();
        let has_row = matches!(
            current_source_of_truth(ctx, source_of_truth, repo_id, repo_name).await,
            Ok(Some(_))
        );
        if !has_head && !has_row {
            println!("{repo_name} (id {repo_id}): {scheme:?} repo, nothing to do");
            return Ok(None);
        }
    }
    let done = bootstrap_git(ctx, repo_id, repo_name, symrefs, source_of_truth, options).await?;
    println!(
        "{repo_name} (id {repo_id}): HEAD: {}, source of truth: {}",
        done.head.describe(),
        done.source_of_truth.describe(),
    );
    if !done.is_complete() {
        return Ok(Some("is not bootstrapped".to_owned()));
    }
    match (options.git_server_url, &done.head) {
        (Some(base_url), Outcome::Present(stored) | Outcome::Created(stored)) => {
            let bookmark = BookmarkKey::new(stored.strip_prefix("refs/").unwrap_or(stored))?;
            let exists = repo
                .bookmarks
                .get(ctx.clone(), &bookmark, Freshness::MostRecent)
                .await?
                .is_some();
            served_head_problem(options, base_url, repo_name, stored, exists).await
        }
        _ => Ok(None),
    }
}

/// Whether a branch may be named this: what `git check-ref-format` accepts,
/// in ASCII, which is all a bookmark name can hold.
fn check_branch_name(name: &str) -> Result<()> {
    let bad_char = |c: char| !c.is_ascii_graphic() || "~^:?*[\\".contains(c);
    let bad_part = |part: &str| part.is_empty() || part.starts_with('.') || part.ends_with(".lock");
    if name.is_empty()
        || name == "@"
        || name.starts_with('-')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("@{")
        || name.chars().any(bad_char)
        || name.split('/').any(bad_part)
    {
        bail!("{name:?} is not a valid branch name");
    }
    Ok(())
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
    check_branch_name(default_branch).context("--default-branch")?;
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
        git_server_url: args.git_server_url.as_deref(),
        git_command: &args.git_command_path,
    };
    // One repo that fails must not keep the others from being bootstrapped.
    let mut failed = Vec::new();
    for repo in &repos {
        match bootstrap(&ctx, &app, repo, options).await {
            Ok(None) => {}
            Ok(Some(lack)) => failed.push(format!("{} {lack}", describe(repo))),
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
            git_server_url: None,
            git_command: "git",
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

    #[mononoke::fbinit_test]
    async fn a_row_that_closed_another_repo_is_not_replaced(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (symrefs, sot) = stores();
        // A retired repo's locked row, and a new repo that was given its id.
        set_source_of_truth(&ctx, &sot, REPO, "retired", GitSourceOfTruth::Locked, false).await?;
        let replace = Options {
            replace_stale_rows: true,
            ..options("main", false)
        };
        let err = bootstrap_git(&ctx, REPO, "repo", &symrefs, &sot, replace)
            .await
            .expect_err("a locked row is not replaced");
        assert!(format!("{err:#}").contains("which is locked"), "{err:#}");
        let rows = sot.get_any(&ctx).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repo_name.0, "retired");
        assert_eq!(rows[0].source_of_truth, GitSourceOfTruth::Locked);

        // Whoever names the state may replace it.
        set_source_of_truth(&ctx, &sot, REPO, "repo", GitSourceOfTruth::Locked, true).await?;
        let rows = sot.get_any(&ctx).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repo_name.0, "repo");
        assert_eq!(rows[0].source_of_truth, GitSourceOfTruth::Locked);
        Ok(())
    }

    #[mononoke::test]
    fn branch_names_are_checked() {
        for name in ["main", "release/1.2", "a-b_c", "v1.0"] {
            check_branch_name(name).unwrap_or_else(|err| panic!("{name}: {err}"));
        }
        for name in [
            "",
            "has space",
            "../../etc",
            "a..b",
            "line\nbreak",
            "-dash",
            "end.",
            "a//b",
            "/a",
            "a/",
            ".hidden",
            "a/.b",
            "x.lock",
            "a:b",
            "a?b",
            "a*b",
            "a[b",
            "a\\b",
            "a~1",
            "a^",
            "@",
            "a@{b",
            "caf\u{e9}",
        ] {
            assert!(check_branch_name(name).is_err(), "{name:?} is accepted");
        }
    }

    #[mononoke::test]
    fn served_head_is_read_from_ls_remote() {
        let stored = "refs/heads/main";
        let served = "ref: refs/heads/main\tHEAD\n1234\tHEAD\n1234\trefs/heads/main\n";
        assert_eq!(
            parse_served_head(served, stored),
            (Some(stored.to_owned()), true)
        );
        // A server that loaded the repo before its HEAD was created.
        let stale = "1234\trefs/heads/main\n";
        assert_eq!(parse_served_head(stale, stored), (None, true));
        let other = "ref: refs/heads/trunk\tHEAD\n1234\tHEAD\n1234\trefs/heads/main\n";
        assert_eq!(
            parse_served_head(other, stored),
            (Some("refs/heads/trunk".to_owned()), true)
        );
        // An empty repo shows nothing either way.
        assert_eq!(parse_served_head("", stored), (None, false));
    }
}
