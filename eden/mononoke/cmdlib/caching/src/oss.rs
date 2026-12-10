/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use anyhow::Result;
use fbinit::FacebookInit;

use super::settings::CachelibSettings;

/// Create the in-process cache and the pools the rest of Mononoke looks up
/// by name. A pool whose size is not set gets a twentieth of the cache, or
/// a fixed small size; the blob pool gets what is left.
pub fn init_cachelib_from_settings(fb: FacebookInit, settings: CachelibSettings) -> Result<()> {
    cachelib::init_cache(fb, cachelib::LruCacheConfig::new(settings.cache_size))?;

    let share = settings.cache_size / 20;
    let small = share.min(32 * 1024 * 1024);
    // Mappings no server of a default deployment reads.
    let unused = 1024;
    let pools = [
        ("blobstore-presence", settings.presence_cache_size, share),
        ("commit_graph", settings.commit_graph_cache_size, share),
        (
            "commit_derived_data_mapping",
            settings.commit_derived_data_mapping_cache_size,
            small,
        ),
        ("filenodes", settings.filenodes_cache_size, share),
        (
            "filenodes_history",
            settings.filenodes_history_cache_size,
            share,
        ),
        (
            "hg_mutation_store",
            settings.hg_mutation_store_cache_size,
            share,
        ),
        ("bonsai_hg_mapping", settings.idmapping_cache_size, share),
        (
            "bonsai_git_mapping",
            settings.bonsai_git_mapping_cache_size,
            share,
        ),
        (
            "bonsai_globalrev_mapping",
            settings.globalrev_cache_size,
            unused,
        ),
        ("bonsai_svnrev_mapping", settings.svnrev_cache_size, unused),
        (
            "bonsai_p4_mapping",
            settings.p4_changelist_cache_size,
            unused,
        ),
        ("phases", settings.phases_cache_size, share),
        ("mutable_renames", settings.mutable_renames_cache_size, small),
        ("sql", settings.sql_cache_size, small),
        (
            "synced_commit_mapping",
            settings.synced_commit_mapping_cache_size,
            small,
        ),
    ];
    for (name, size, default) in pools {
        cachelib::get_or_create_volatile_pool(name, size.unwrap_or(default))?;
    }
    cachelib::get_or_create_volatile_pool(
        "blobstore-blobs",
        settings
            .blob_cache_size
            .unwrap_or(cachelib::get_available_space()?),
    )?;
    Ok(())
}
