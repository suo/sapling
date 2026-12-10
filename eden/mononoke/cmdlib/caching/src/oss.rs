/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The in-process cache of open source builds (`--cache-mode=local-only`).
//!
//! Every server process has its own cache and nothing invalidates an entry
//! but its expiry or eviction, so what is cached is what does not change:
//!
//! | Cached | Another process can serve an old value for |
//! |---|---|
//! | Blobs of the repo blobstore, and that a blob exists | never in normal operation: a key's content does not change, and absence is not cached |
//! | Commit graph edges, Bonsai-Git and Bonsai-Mercurial mappings, public phases, filenodes of a file version, derived data mappings | never in normal operation: written once, and a miss is not cached |
//! | All filenodes of a path | until evicted; readers treat it as a prefetch and look missing ones up |
//! | Mercurial mutation history | 1 hour; "no history" is not cached |
//! | Mutable renames | 1 minute; "no rename" is not cached |
//! | SQL queries marked cacheable | their own lifetime; with the knob `pushredirection_config_cache_ttl_secs` at 0 the push redirection row never expires |
//!
//! Not cached: bookmarks, Git symbolic refs when their knob says so, the
//! mutable blobstore, the preloaded commit graph and other reloaded blobs.
//! The redaction lists are cached: a list is stored under its hash.
//!
//! Sizes: eight pools get a twentieth of the cache each, four more a
//! twentieth or 32 MiB if that is less, and the blobs the rest: 40 % of a
//! 0.5 GiB cache, 47.5 % of 1 GiB, 59 % of 20 GiB. Four of the eight
//! (filenodes, their history, mutation history, the Bonsai-Mercurial
//! mapping) hold something only for Sapling repositories. Each pool has a
//! size flag (`--filenodes-cache-size` and so on, in bytes).
//!
//! The size is of the bytes asked of the allocator: keys, values, and 200
//! bytes an entry. What the allocator rounds up comes on top.
//!
//! "Normal operation" excludes repairs that change or remove what a key
//! holds: rederiving data in place, unlinking or overwriting a blob,
//! deleting a mapping or commit graph row, changing a commit's phase by
//! hand. After any of these, restart every server: each would otherwise
//! serve what it cached until that entry is evicted.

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
