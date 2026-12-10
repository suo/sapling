/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-repo-manifest-mapping.sql.
-- database: production

-- Bidirectional `(repo_name, repo_branch) <-> (manifest_repo_id, manifest_branch)`
-- membership projection. Keys are git ref names stored as raw bytes so
-- comparisons are byte-exact.
CREATE TABLE IF NOT EXISTS `repo_manifest_mapping` (
  `manifest_repo_id` INT NOT NULL,
  `manifest_branch` VARBINARY(255) NOT NULL,
  `repo_name` VARBINARY(255) NOT NULL,
  `repo_branch` VARBINARY(255) NOT NULL,
  PRIMARY KEY (`manifest_repo_id`, `manifest_branch`, `repo_name`, `repo_branch`),
  -- InnoDB appends the missing primary key columns, so the fan-out read is covered.
  KEY `reverse_idx` (`repo_name`, `repo_branch`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
