/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Bookmark moves from several processes at once, against a MySQL server.
//!
//! Update log ids are allocated as the largest id of the repository plus
//! one, by writers that cannot see each other's uncommitted rows. Readers
//! follow the log by id, so two moves must never commit with the same one.
//!
//! Built only with `--cfg mononoke_test_mysql`, and does nothing unless the
//! environment points the tests at a MySQL server (see
//! `tools/mysql_schema/README.md`). The test starts copies of its own test
//! binary as the writers.

#![cfg(all(not(fbcode_build), mononoke_test_mysql))]

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::env;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use bookmarks::BookmarkKey;
use bookmarks::BookmarkUpdateReason;
use bookmarks::Bookmarks;
use bookmarks::Freshness;
use context::CoreContext;
use dbbookmarks::SqlBookmarks;
use dbbookmarks::SqlBookmarksBuilder;
use fbinit::FacebookInit;
use futures::FutureExt;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::RepositoryId;
use sql_construct::SqlConstruct;
use sql_construct::facebook::FbSqlConstruct;
use sql_ext::mononoke_queries;

const PROCESSES: u64 = 4;
const TASKS: u64 = 8;
const MOVES: u64 = 25;
/// How many bookmarks the tasks of the contended run share.
const SHARED: u64 = 2;
const REPO: RepositoryId = RepositoryId::new(1);

// Set for the copies of this binary that do the writing.
const WORKER_DATABASE: &str = "DBBOOKMARKS_TEST_WORKER_DATABASE";
const WORKER_MODE: &str = "DBBOOKMARKS_TEST_WORKER_MODE";
const WORKER_PROCESS: &str = "DBBOOKMARKS_TEST_WORKER_PROCESS";

mononoke_queries! {
    read SelectLog(repo_id: RepositoryId) -> (String, u64, Option<ChangesetId>, Option<ChangesetId>) {
        "SELECT name, id, from_changeset_id, to_changeset_id
         FROM bookmarks_update_log WHERE repo_id = {repo_id} ORDER BY name, id"
    }

    read SelectBookmarks(repo_id: RepositoryId) -> (String, ChangesetId, Option<u64>) {
        "SELECT name, changeset_id, log_id FROM bookmarks WHERE repo_id = {repo_id}"
    }
}

fn var(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("{name} is not set"))
}

/// A commit id that says who wrote it.
fn commit(mode: &str, process: u64, task: u64, step: u64) -> ChangesetId {
    let mut bytes = [0u8; 32];
    bytes[0] = mode.as_bytes()[0];
    bytes[8..16].copy_from_slice(&process.to_be_bytes());
    bytes[16..24].copy_from_slice(&task.to_be_bytes());
    bytes[24..32].copy_from_slice(&step.to_be_bytes());
    ChangesetId::from_bytes(bytes).unwrap()
}

fn show(id: Option<ChangesetId>) -> String {
    id.map_or("-".to_string(), |id| id.to_string())
}

/// One writer process: `TASKS` tasks that each move a bookmark `MOVES`
/// times. Prints what became of every move.
async fn worker(fb: FacebookInit, database: String) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let mode = var(WORKER_MODE)?;
    let process: u64 = var(WORKER_PROCESS)?.parse()?;
    let builder = SqlBookmarksBuilder::with_oss_mysql(
        var("MONONOKE_TEST_MYSQL_HOST")?,
        env::var("MONONOKE_TEST_MYSQL_PORT").map_or(Ok(3306), |port| port.parse())?,
        database,
        var("MONONOKE_TEST_MYSQL_USER_SECRET")?,
        var("MONONOKE_TEST_MYSQL_PASSWORD_SECRET")?,
        false,
    )
    .await?;
    let store = Arc::new(builder.with_repo_id(REPO));

    let tasks = (0..TASKS).map(|task| {
        let (ctx, store, mode) = (ctx.clone(), store.clone(), mode.clone());
        tokio::spawn(async move {
            let own = mode == "own";
            let key = if own {
                BookmarkKey::new(format!("own/p{process}-t{task}"))?
            } else {
                BookmarkKey::new(format!("shared/{}", task % SHARED))?
            };
            let mut last = None;
            for step in 1..=MOVES {
                let new = commit(&mode, process, task, step);
                // A task with its own bookmark knows where it left it; the
                // others look, and often lose the race to move it.
                let old = if own {
                    last
                } else {
                    store.get(ctx.clone(), &key, Freshness::MostRecent).await?
                };
                let mut txn = store.create_transaction(ctx.clone());
                match old {
                    None => txn.create(&key, new, BookmarkUpdateReason::TestMove)?,
                    Some(old) => txn.update(&key, new, old, BookmarkUpdateReason::TestMove)?,
                }
                match txn.commit().await {
                    Ok(Some(id)) => {
                        println!("MOVE ok {key} {} {new} {id}", show(old));
                        last = Some(new);
                    }
                    Ok(None) => println!("MOVE lost {key} {} {new}", show(old)),
                    Err(err) => {
                        println!("MOVE error {key} {} {new} {}", show(old), format!("{err:#}").replace('\n', " "));
                        // Whether it was applied is not known here.
                        last = store.get(ctx.clone(), &key, Freshness::MostRecent).await?;
                    }
                }
            }
            anyhow::Ok(())
        })
    });
    for task in tasks.collect::<Vec<_>>() {
        task.await??;
    }
    Ok(())
}

#[derive(Default)]
struct Outcome {
    /// (bookmark, from, to) of the moves the writers saw succeed.
    ok: Vec<(String, String, String)>,
    lost: usize,
    errors: Vec<String>,
}

/// Run the writer processes for `mode` while a subscription follows the
/// bookmarks, then compare what they report with the tables.
async fn run(ctx: &CoreContext, store: &SqlBookmarks, database: &str, mode: &str) -> Result<()> {
    let test_binary = env::current_exe()?;
    let mut subscription = store.create_subscription(ctx, Freshness::MostRecent).await?;
    let mut writers = Vec::new();
    for process in 1..=PROCESSES {
        // The one test of that name, in which a writer is this function's
        // caller again.
        let writer = Command::new(&test_binary)
            .args(["bookmark_moves_from_several_processes", "--nocapture", "--test-threads", "1"])
            .env(WORKER_DATABASE, database)
            .env(WORKER_MODE, mode)
            .env(WORKER_PROCESS, process.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        writers.push(tokio::task::spawn_blocking(move || writer.wait_with_output()));
    }
    let mut refreshes = 0;
    while writers.iter().any(|writer| !writer.is_finished()) {
        subscription.refresh(ctx).await?;
        refreshes += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let mut outcome = Outcome::default();
    for writer in writers {
        let output = writer.await??;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            bail!("a writer failed: {stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        }
        for line in stdout.lines() {
            let Some(at) = line.find("MOVE ") else {
                continue;
            };
            let words: Vec<&str> = line[at..].splitn(6, ' ').collect();
            match words.as_slice() {
                ["MOVE", "ok", key, old, new, _id] => {
                    outcome.ok.push((key.to_string(), old.to_string(), new.to_string()))
                }
                ["MOVE", "lost", ..] => outcome.lost += 1,
                ["MOVE", "error", _key, _old, _new, error] => outcome.errors.push(error.to_string()),
                _ => bail!("unexpected line from a writer: {line}"),
            }
        }
    }
    let attempts = (PROCESSES * TASKS * MOVES) as usize;
    assert_eq!(outcome.ok.len() + outcome.lost + outcome.errors.len(), attempts);

    let conn = store.write_connection();
    let tel = ctx.sql_query_telemetry();
    let log: Vec<_> = SelectLog::query(conn, tel.clone(), &REPO)
        .await?
        .into_iter()
        .filter(|(name, ..)| name.starts_with(mode))
        .collect();
    let bookmarks: HashMap<String, (ChangesetId, Option<u64>)> =
        SelectBookmarks::query(conn, tel, &REPO)
            .await?
            .into_iter()
            .filter(|(name, ..)| name.starts_with(mode))
            .map(|(name, value, log_id)| (name, (value, log_id)))
            .collect();
    println!(
        "{mode}: {} moved, {} lost the race for a bookmark, {} failed; {} log rows; {refreshes} refreshes",
        outcome.ok.len(),
        outcome.lost,
        outcome.errors.len(),
        log.len(),
    );
    for (error, count) in count(outcome.errors.iter().map(|e| e.chars().take(140).collect::<String>())) {
        println!("  {count} x {error}");
    }

    // No id is used twice in the repository.
    let mut ids: Vec<u64> = SelectLog::query(conn, ctx.sql_query_telemetry(), &REPO)
        .await?
        .into_iter()
        .map(|(_, id, ..)| id)
        .collect();
    let rows = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), rows, "update log ids repeat");

    // The log of each bookmark is one chain, which ends at the bookmark.
    let mut chains: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for (name, id, from, to) in &log {
        chains.entry(name).or_default().push((*id, *from, *to));
    }
    assert_eq!(chains.len(), bookmarks.len());
    for (name, chain) in &chains {
        let mut at = None;
        for (id, from, to) in chain {
            assert_eq!(*from, at, "{name}: log entry {id} does not start where the one before ended");
            at = *to;
        }
        let (value, log_id) = bookmarks[*name];
        assert_eq!(Some(value), at, "{name} is not where its log ends");
        assert_eq!(log_id, chain.last().map(|(id, ..)| *id), "{name} does not point at its last log entry");
    }

    // The log is what the writers saw happen. A move that failed may have
    // been applied all the same, so that many rows may be unaccounted for.
    let mut logged = count(log.iter().map(|(name, _, from, to)| (name.clone(), show(*from), show(*to))));
    for moved in &outcome.ok {
        let left = logged.get_mut(moved).with_context(|| format!("{moved:?} is not in the log"))?;
        assert!(*left > 0, "{moved:?} is in the log fewer times than it was reported");
        *left -= 1;
    }
    let unreported: usize = logged.values().sum();
    assert!(unreported <= outcome.errors.len(), "{unreported} log rows that no writer reported");

    // The subscription, which follows the log by id, has caught up.
    subscription.refresh(ctx).await?;
    subscription.refresh(ctx).await?;
    let view = subscription.bookmarks();
    for (name, (value, _)) in &bookmarks {
        let key = BookmarkKey::new(name)?;
        assert_eq!(view.get(&key).map(|(id, ..)| *id), Some(*value), "the subscription is behind on {name}");
    }

    // Losing a race for the next id is retried, not reported: nearly every
    // move of a bookmark nobody else touches goes through.
    if mode == "own" {
        assert!(
            outcome.ok.len() * 10 >= attempts * 9,
            "only {} of {attempts} moves of uncontended bookmarks succeeded",
            outcome.ok.len()
        );
    } else {
        assert!(outcome.ok.len() >= SHARED as usize);
    }
    Ok(())
}

fn count<T: Ord>(items: impl Iterator<Item = T>) -> BTreeMap<T, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(item).or_default() += 1;
    }
    counts
}

#[mononoke::fbinit_test]
async fn bookmark_moves_from_several_processes(fb: FacebookInit) -> Result<()> {
    if let Ok(database) = env::var(WORKER_DATABASE) {
        return worker(fb, database).await;
    }
    let ctx = CoreContext::test_mock(fb);
    let store = SqlBookmarksBuilder::with_sqlite_in_memory()?.with_repo_id(REPO);
    if !store.write_connection().is_stock_mysql() {
        eprintln!("the tests are not pointed at a MySQL server: skipping");
        return Ok(());
    }
    let database = sql_ext::oss_mysql::database_name(store.write_connection())
        .context("the database of a MySQL connection")?;
    // Every task has its own bookmark: they only contend for log ids.
    run(&ctx, &store, &database, "own").await?;
    // A few bookmarks for all tasks: compare-and-swap decides.
    run(&ctx, &store, &database, "shared").await
}

/// A name that does not fit the column is refused, not stored cut short
/// (where a second, different long name would then pass for the first).
#[mononoke::fbinit_test]
async fn a_bookmark_name_that_is_too_long_is_an_error(fb: FacebookInit) -> Result<()> {
    if env::var(WORKER_DATABASE).is_ok() {
        return Ok(());
    }
    let ctx = CoreContext::test_mock(fb);
    let store = SqlBookmarksBuilder::with_sqlite_in_memory()?.with_repo_id(REPO);
    if !store.write_connection().is_stock_mysql() {
        return Ok(());
    }
    let long = format!("scratch/{}", "a".repeat(600));
    let one = BookmarkKey::new(format!("{long}-one"))?;
    let mut txn = store.create_transaction(ctx.clone());
    txn.create_scratch(&one, commit("x", 9, 9, 1))?;
    let err = txn.commit().await.unwrap_err();
    assert!(format!("{err:#}").contains("does not fit column `name` of `bookmarks`"), "{err:#}");
    assert_eq!(store.get(ctx.clone(), &one, Freshness::MostRecent).await?, None);
    assert!(SelectBookmarks::query(store.write_connection(), ctx.sql_query_telemetry(), &REPO).await?.is_empty());

    // As long as the column allows is fine.
    let fits = BookmarkKey::new(format!("scratch/{}", "a".repeat(504)))?;
    let mut txn = store.create_transaction(ctx.clone());
    txn.create_scratch(&fits, commit("x", 9, 9, 2))?;
    assert!(txn.commit().await?.is_some());
    assert_eq!(
        store.get(ctx, &fits, Freshness::MostRecent).await?,
        Some(commit("x", 9, 9, 2))
    );
    Ok(())
}

/// The schema keeps log ids unique within a repository, so the mode that
/// allocates them per bookmark name has to stay off. Turned on all the
/// same, it fails instead of storing an id twice.
#[mononoke::fbinit_test]
async fn log_ids_by_name_are_refused(fb: FacebookInit) -> Result<()> {
    if env::var(WORKER_DATABASE).is_ok() {
        return Ok(());
    }
    let ctx = CoreContext::test_mock(fb);
    let store = SqlBookmarksBuilder::with_sqlite_in_memory()?.with_repo_id(REPO);
    if !store.write_connection().is_stock_mysql() {
        return Ok(());
    }
    let knobs = JustKnobsInMemory::new(HashMap::from(
        [
            "scm/mononoke_bookmark_log_migration:bookmark_log_ids_by_name",
            "scm/mononoke_bookmark_log_migration:bookmark_log_guard_enabled",
        ]
        .map(|knob| (knob.to_owned(), KnobVal::Bool(true))),
    ));
    let (one, two) = (BookmarkKey::new("one")?, BookmarkKey::new("two")?);
    with_just_knobs_async(
        knobs,
        async {
            let mut txn = store.create_transaction(ctx.clone());
            txn.create(&one, commit("n", 1, 1, 1), BookmarkUpdateReason::TestMove)?;
            assert!(txn.commit().await?.is_some());
            // The first id of another name is the first id of that one again.
            let mut txn = store.create_transaction(ctx.clone());
            txn.create(&two, commit("n", 1, 1, 2), BookmarkUpdateReason::TestMove)?;
            let err = txn.commit().await.unwrap_err();
            assert!(format!("{err:#}").contains("Duplicate entry"), "{err:#}");
            anyhow::Ok(())
        }
        .boxed(),
    )
    .await?;
    assert_eq!(store.get(ctx.clone(), &two, Freshness::MostRecent).await?, None);
    let log = SelectLog::query(store.write_connection(), ctx.sql_query_telemetry(), &REPO).await?;
    assert_eq!(log.len(), 1);
    Ok(())
}
