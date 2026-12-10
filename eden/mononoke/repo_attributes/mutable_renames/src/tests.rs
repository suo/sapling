/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use anyhow::Error;
use commit_graph::BaseCommitGraphWriter;
use commit_graph::CommitGraph;
use commit_graph::CommitGraphWriter;
use fbinit::FacebookInit;
use in_memory_commit_graph_storage::InMemoryCommitGraphStorage;
use mononoke_macros::mononoke;
use mononoke_types_mocks::changesetid::ONES_CSID;
use mononoke_types_mocks::changesetid::TWOS_CSID;
use mononoke_types_mocks::hash::ONES;
use mononoke_types_mocks::hash::TWOS;
use mononoke_types_mocks::repo::REPO_ZERO;
use repo_identity::RepoIdentity;

use super::*;

async fn setup_commit_graph(ctx: &CoreContext) -> Result<CommitGraph, Error> {
    let storage = InMemoryCommitGraphStorage::new(Arc::new(RepoIdentity::new(
        REPO_ZERO,
        "test_repo".to_string(),
    )));
    let commit_graph = CommitGraph::new(Arc::new(storage));
    let commit_graph_writer = BaseCommitGraphWriter::new(commit_graph.clone());

    commit_graph_writer
        .add(ctx, ONES_CSID, vec![].into(), vec![])
        .await?;
    commit_graph_writer
        .add(ctx, TWOS_CSID, vec![ONES_CSID].into(), vec![])
        .await?;

    Ok(commit_graph)
}

#[mononoke::fbinit_test]
async fn test_simple(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlMutableRenamesStore::with_sqlite_in_memory()?;
    let mutable_renames = MutableRenames::new_test(RepositoryId::new(0), store);
    let commit_graph = setup_commit_graph(&ctx).await?;

    let dst_path = MPath::new("dstpath")?;
    let src_path = MPath::new("srcpath")?;
    let entry = MutableRenameEntry::new(
        TWOS_CSID,
        dst_path.clone(),
        ONES_CSID,
        src_path,
        Entry::Leaf(FileUnodeId::new(ONES)),
    )?;

    mutable_renames
        .add_or_overwrite_renames(&ctx, &commit_graph, vec![entry.clone()])
        .await?;
    let res = mutable_renames
        .get_rename(&ctx, TWOS_CSID, dst_path)
        .await?;

    assert_eq!(Some(entry), res);
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_insert_multiple(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlMutableRenamesStore::with_sqlite_in_memory()?;
    let mutable_renames = MutableRenames::new_test(RepositoryId::new(0), store);
    let commit_graph = setup_commit_graph(&ctx).await?;

    let first_dst_path = MPath::new("first_dstpath")?;
    let first_src_path = MPath::new("second_srcpath")?;
    let first_entry = MutableRenameEntry::new(
        TWOS_CSID,
        first_dst_path.clone(),
        ONES_CSID,
        first_src_path,
        Entry::Leaf(FileUnodeId::new(ONES)),
    )?;

    let second_dst_path = MPath::new("second_dstpath")?;
    let second_src_path = MPath::new("second_srcpath")?;
    let second_entry = MutableRenameEntry::new(
        TWOS_CSID,
        second_dst_path.clone(),
        ONES_CSID,
        second_src_path,
        Entry::Leaf(FileUnodeId::new(TWOS)),
    )?;

    mutable_renames
        .add_or_overwrite_renames(
            &ctx,
            &commit_graph,
            vec![first_entry.clone(), second_entry.clone()],
        )
        .await?;
    let res = mutable_renames
        .get_rename(&ctx, TWOS_CSID, second_dst_path)
        .await?;

    assert_eq!(Some(second_entry), res);

    let res = mutable_renames
        .get_rename(&ctx, TWOS_CSID, first_dst_path)
        .await?;

    assert_eq!(Some(first_entry), res);
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_overwrite(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlMutableRenamesStore::with_sqlite_in_memory()?;
    let mutable_renames = MutableRenames::new_test(RepositoryId::new(0), store);
    let commit_graph = setup_commit_graph(&ctx).await?;

    let dst_path = MPath::new("first_dstpath")?;
    let first_src_path = MPath::new("first_srcpath")?;
    let first_entry = MutableRenameEntry::new(
        TWOS_CSID,
        dst_path.clone(),
        ONES_CSID,
        first_src_path.clone(),
        Entry::Leaf(FileUnodeId::new(ONES)),
    )?;

    mutable_renames
        .add_or_overwrite_renames(&ctx, &commit_graph, vec![first_entry.clone()])
        .await?;

    let second_src_path = MPath::new("second_srcpath")?;
    let second_entry = MutableRenameEntry::new(
        TWOS_CSID,
        dst_path.clone(),
        ONES_CSID,
        second_src_path,
        Entry::Leaf(FileUnodeId::new(TWOS)),
    )?;

    assert_ne!(first_entry, second_entry);
    mutable_renames
        .add_or_overwrite_renames(&ctx, &commit_graph, vec![second_entry.clone()])
        .await?;

    let res = mutable_renames
        .get_rename(&ctx, TWOS_CSID, dst_path)
        .await?;

    assert_eq!(Some(second_entry), res);
    Ok(())
}

/// A rename added after a server answered "no rename" is seen at once.
#[cfg(not(fbcode_build))]
#[mononoke::fbinit_test]
async fn a_rename_added_after_a_lookup_is_seen(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlMutableRenamesStore::with_sqlite_in_memory()?;
    let mutable_renames = MutableRenames::new_test(RepositoryId::new(0), store);
    let commit_graph = setup_commit_graph(&ctx).await?;
    let dst_path = MPath::new("dstpath")?;

    assert!(!mutable_renames.has_rename(&ctx, TWOS_CSID).await?);
    assert_eq!(
        mutable_renames
            .get_rename(&ctx, TWOS_CSID, dst_path.clone())
            .await?,
        None
    );
    assert!(
        mutable_renames
            .get_cs_ids_with_rename(&ctx, dst_path.clone())
            .await?
            .is_empty()
    );

    let entry = MutableRenameEntry::new(
        TWOS_CSID,
        dst_path.clone(),
        ONES_CSID,
        MPath::new("srcpath")?,
        Entry::Leaf(FileUnodeId::new(ONES)),
    )?;
    mutable_renames
        .add_or_overwrite_renames(&ctx, &commit_graph, vec![entry.clone()])
        .await?;

    assert!(mutable_renames.has_rename(&ctx, TWOS_CSID).await?);
    assert_eq!(
        mutable_renames
            .get_rename(&ctx, TWOS_CSID, dst_path.clone())
            .await?,
        Some(entry)
    );
    assert_eq!(
        mutable_renames.get_cs_ids_with_rename(&ctx, dst_path).await?,
        hashset![TWOS_CSID]
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn cache_keys_are_per_repository(fb: FacebookInit) -> Result<(), Error> {
    use caching_ext::KeyedEntityStore;

    let ctx = CoreContext::test_mock(fb);
    let renames = |repo_id| -> Result<MutableRenames, Error> {
        Ok(MutableRenames::new_test(
            RepositoryId::new(repo_id),
            SqlMutableRenamesStore::with_sqlite_in_memory()?,
        ))
    };
    let (one, two) = (renames(1)?, renames(2)?);
    let handlers = |renames: &MutableRenames| renames.cache_handlers.clone().unwrap();
    let (one_handlers, two_handlers) = (handlers(&one), handlers(&two));

    for path in [MPath::ROOT, MPath::new("dir/file")?] {
        let rename = RenameKey::new(ONES_CSID, path.clone());
        assert_ne!(
            one_handlers.get_rename(&one, &ctx).get_cache_key(&rename),
            two_handlers.get_rename(&two, &ctx).get_cache_key(&rename),
        );
        let cs_ids = GetCsIdsKey::new(path);
        assert_ne!(
            one_handlers
                .get_cs_ids_with_rename(&one, &ctx)
                .get_cache_key(&cs_ids),
            two_handlers
                .get_cs_ids_with_rename(&two, &ctx)
                .get_cache_key(&cs_ids),
        );
    }
    assert_ne!(
        one_handlers.has_rename(&one, &ctx).get_cache_key(&ONES_CSID),
        two_handlers.has_rename(&two, &ctx).get_cache_key(&ONES_CSID),
    );
    Ok(())
}
