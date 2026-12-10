/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-repo-metadata-info.sql.
-- database: production

-- The last bonsai changeset whose metadata was logged, per repo and bookmark.
CREATE TABLE IF NOT EXISTS `repo_metadata_info` (
  `repo_id` INT UNSIGNED NOT NULL, -- The ID of the repo for which this entry exists
  `bookmark_name` VARCHAR(512) NOT NULL, -- The name of the bookmark
  `changeset_id` VARBINARY(32) NOT NULL, -- The changeset processed successfully for the bookmark
  `last_updated_timestamp` BIGINT NOT NULL, -- The unix timestamp of the last successful update
  PRIMARY KEY (`repo_id`, `bookmark_name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
