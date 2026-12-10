/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-repo-metadata-full-run-info.sql.
-- database: production

-- When the last full mode run completed for each repo, and the fallback
-- bookmark chosen for it.
CREATE TABLE IF NOT EXISTS `repo_metadata_full_run_info` (
  `repo_id` INT UNSIGNED NOT NULL, -- The ID of the repo
  `last_full_run_timestamp` BIGINT NOT NULL, -- Unix timestamp of last successful full run
  `fallback_bookmark` VARCHAR(512) DEFAULT NULL, -- The fallback bookmark chosen for the repo, NULL if none
  PRIMARY KEY (`repo_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
