/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in the `CREATION_QUERY` of `StreamingCloneBuilder` (src/lib.rs).
-- database: production
-- sqlite-schema: ../src/lib.rs

CREATE TABLE IF NOT EXISTS `streaming_changelog_chunks` (
  `repo_id` INT NOT NULL,
  `tag` VARBINARY(100) NOT NULL DEFAULT '',
  `chunk_num` INT NOT NULL,
  `idx_blob_name` VARBINARY(4096) NOT NULL,
  `idx_size` INT NOT NULL,
  `data_blob_name` VARBINARY(4096) NOT NULL,
  `data_size` INT NOT NULL,
  PRIMARY KEY (`repo_id`, `tag`, `chunk_num`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
