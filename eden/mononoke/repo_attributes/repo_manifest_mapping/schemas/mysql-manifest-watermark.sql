/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-manifest-watermark.sql.
-- database: production

-- Per-manifest-branch tailer watermark: the last processed
-- bookmarks_update_log id for each manifest branch.
CREATE TABLE IF NOT EXISTS `manifest_watermark` (
  `repo_id` INT NOT NULL,
  `manifest_branch` VARBINARY(255) NOT NULL,
  `log_id` BIGINT NOT NULL,
  -- Unix seconds of the branch's last non-service bookmark move or named land; NULL = never.
  `last_landed_at` BIGINT DEFAULT NULL,
  PRIMARY KEY (`repo_id`, `manifest_branch`),
  -- Serves `ORDER BY log_id DESC LIMIT 1` without a filesort.
  KEY `read_cursor_idx` (`repo_id`, `log_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
