/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use anyhow::Error;
use context::CoreContext;
use context::PerfCounterType;
use fbinit::FacebookInit;
use filenodes::FilenodeInfo;
use filenodes::PreparedFilenode;
use mercurial_types_mocks::nodehash::ONES_CSID;
use mercurial_types_mocks::nodehash::ONES_FNID;
use mononoke_macros::mononoke;
use mononoke_types::RepoPath;
use mononoke_types_mocks::repo::REPO_ZERO;
use vec1::vec1;

use super::util::build_reader_writer;
use super::util::build_shard;

#[mononoke::fbinit_test]
async fn test_batching(fb: FacebookInit) -> Result<(), Error> {
    let (_, writer) = build_reader_writer(vec1![build_shard()?, build_shard()?]);

    let ctx = CoreContext::test_mock(fb);

    let filenodes = vec!["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"]
        .into_iter()
        .map(|p| PreparedFilenode {
            path: RepoPath::file(p).unwrap(),
            info: FilenodeInfo {
                filenode: ONES_FNID,
                p1: None,
                p2: None,
                copyfrom: None,
                linknode: ONES_CSID,
            },
        })
        .collect();

    writer
        .insert_filenodes(&ctx, REPO_ZERO, filenodes, false)
        .await?
        .do_not_handle_disabled_filenodes()?;

    // 1 for paths, 1 for filenodes, per shard.
    assert_eq!(
        ctx.perf_counters().get_counter(PerfCounterType::SqlWrites),
        4
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_no_empty_queries(fb: FacebookInit) -> Result<(), Error> {
    let (_, writer) = build_reader_writer(vec1![build_shard()?, build_shard()?]);

    let ctx = CoreContext::test_mock(fb);

    let filenodes = vec![PreparedFilenode {
        path: RepoPath::file("a").unwrap(),
        info: FilenodeInfo {
            filenode: ONES_FNID,
            p1: None,
            p2: None,
            copyfrom: None,
            linknode: ONES_CSID,
        },
    }];

    writer
        .insert_filenodes(&ctx, REPO_ZERO, filenodes, false)
        .await?
        .do_not_handle_disabled_filenodes()?;

    // 1 for paths, 1 for filenodes.
    assert_eq!(
        ctx.perf_counters().get_counter(PerfCounterType::SqlWrites),
        2
    );

    Ok(())
}

/// A path longer than the `paths` column is refused, not stored cut short.
/// MySQL only: SQLite columns have no length.
#[cfg(all(not(fbcode_build), mononoke_test_mysql))]
#[mononoke::fbinit_test]
async fn test_path_too_long_for_the_column(fb: FacebookInit) -> Result<(), Error> {
    let shard = build_shard()?;
    if !shard.is_stock_mysql() {
        return Ok(());
    }
    let (reader, writer) = build_reader_writer(vec1![shard]);
    let reader = std::sync::Arc::new(reader);
    let ctx = CoreContext::test_mock(fb);
    let filenode = |path: String| PreparedFilenode {
        path: RepoPath::file(path.as_str()).unwrap(),
        info: FilenodeInfo {
            filenode: ONES_FNID,
            p1: None,
            p2: None,
            copyfrom: None,
            linknode: ONES_CSID,
        },
    };
    let path_of = |bytes: usize| {
        let mut path = vec!["d".repeat(200); bytes / 201].join("/");
        path.push('/');
        path.push_str(&"f".repeat(bytes - path.len()));
        path
    };

    let long = filenode(path_of(5010));
    let err = writer
        .insert_filenodes(&ctx, REPO_ZERO, vec![long.clone()], false)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("5010 bytes does not fit column `path` of `paths`"),
        "{err:#}"
    );
    let found = reader
        .clone()
        .get_filenode(&ctx, REPO_ZERO, &long.path, ONES_FNID)
        .await?
        .do_not_handle_disabled_filenodes()?;
    assert_eq!(found, None);

    let fits = filenode(path_of(4096));
    writer
        .insert_filenodes(&ctx, REPO_ZERO, vec![fits.clone()], false)
        .await?
        .do_not_handle_disabled_filenodes()?;
    let found = reader
        .clone()
        .get_filenode(&ctx, REPO_ZERO, &fits.path, ONES_FNID)
        .await?
        .do_not_handle_disabled_filenodes()?;
    assert_eq!(found, Some(fits.info));
    Ok(())
}
