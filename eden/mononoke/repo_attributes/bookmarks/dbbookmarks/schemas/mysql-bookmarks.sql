/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-bookmarks.sql.
-- database: bookmarks
--
-- Update log ids are allocated per repository, as the largest id plus one,
-- by writers that do not see each other's uncommitted rows. The unique key
-- on (repo_id, id) of the log makes the second of two writers that picked
-- the same id fail when it adds its log row, which is where the store
-- expects it and tries again; readers that follow the log by id depend on
-- ids not repeating.
--
-- `bookmarks.log_id` is not unique by a key of its own: it is the id of a
-- log row of the same transaction, so the log's key covers it. A key there
-- would fail a writer one statement earlier, where the store does not try
-- again and, for a new bookmark, takes the ignored insert for "the bookmark
-- exists".
--
-- The SQLite schema has a plain index on the log too, for a mode in which
-- ids are allocated per bookmark name (the `bookmark_log_ids_by_name` knobs,
-- off by default). Ids then repeat within a repository, so before turning
-- that mode on the key has to become a plain index again, in a new
-- migration.
-- parity: stricter-key bookmarks_update_log (repo_id, id)

CREATE TABLE IF NOT EXISTS `bookmarks` (
  `repo_id` INT UNSIGNED NOT NULL,
  `name` VARCHAR(512) NOT NULL,
  `changeset_id` VARBINARY(32) NOT NULL,
  -- this column is named 'hg_kind' for historical reasons, but applies for non-Mercurial uses (e.g. phase calculations)
  `hg_kind` VARCHAR(32) NOT NULL DEFAULT 'pull_default',
  -- Distinguish between different categories of bookmarks:
  -- branch, tag or note
  `category` VARCHAR(32) NOT NULL DEFAULT 'branch',
  `log_id` BIGINT DEFAULT NULL,
  PRIMARY KEY (`repo_id`, `name`, `category`),
  KEY `repo_id_log_id` (`repo_id`, `log_id`),
  KEY `repo_id_hg_kind_category` (`repo_id`, `hg_kind`, `category`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `bookmarks_update_log` (
  `id` BIGINT NOT NULL,
  `repo_id` INT UNSIGNED NOT NULL,
  `name` VARCHAR(512) NOT NULL,
  `from_changeset_id` VARBINARY(32) DEFAULT NULL,
  `to_changeset_id` VARBINARY(32) DEFAULT NULL,
  `reason` VARCHAR(32) NOT NULL,
  `timestamp` BIGINT NOT NULL,
  `category` VARCHAR(32) NOT NULL DEFAULT 'branch',
  PRIMARY KEY (`repo_id`, `name`, `id`),
  UNIQUE KEY `repo_id_id` (`repo_id`, `id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `bookmarks_update_log_lock` (
  `repo_id` INT UNSIGNED NOT NULL,
  `id` BIGINT NOT NULL,
  PRIMARY KEY (`repo_id`, `id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
