/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-bookmarks.sql.
-- database: bookmarks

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
  KEY `repo_id_id` (`repo_id`, `id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `bookmarks_update_log_lock` (
  `repo_id` INT UNSIGNED NOT NULL,
  `id` BIGINT NOT NULL,
  PRIMARY KEY (`repo_id`, `id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
