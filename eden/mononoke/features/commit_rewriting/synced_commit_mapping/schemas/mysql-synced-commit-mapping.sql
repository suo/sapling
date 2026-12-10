/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-synced-commit-mapping.sql.
-- database: bookmarks

-- See sqlite-synced-commit-mapping.sql for what each table means.
CREATE TABLE IF NOT EXISTS `synced_commit_mapping` (
  `mapping_id` BIGINT NOT NULL AUTO_INCREMENT,
  `small_repo_id` INT NOT NULL,
  `small_bcs_id` BINARY(32) NOT NULL,
  `large_repo_id` INT NOT NULL,
  `large_bcs_id` BINARY(32) NOT NULL,
  `sync_map_version_name` VARCHAR(255) DEFAULT NULL,
  `source_repo` VARCHAR(255) DEFAULT NULL, -- 'small' or 'large'
  PRIMARY KEY (`mapping_id`),
  UNIQUE KEY `small_repo_id_large_repo_id_large_bcs_id` (`small_repo_id`, `large_repo_id`, `large_bcs_id`),
  KEY `small_bcs_key` (`large_repo_id`, `small_repo_id`, `small_bcs_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `synced_working_copy_equivalence` (
  `mapping_id` BIGINT NOT NULL AUTO_INCREMENT,
  `small_repo_id` INT NOT NULL,
  `small_bcs_id` BINARY(32) DEFAULT NULL,
  `large_repo_id` INT NOT NULL,
  `large_bcs_id` BINARY(32) NOT NULL,
  `sync_map_version_name` VARCHAR(255) DEFAULT NULL,
  PRIMARY KEY (`mapping_id`),
  UNIQUE KEY `large_repo_id_small_repo_id_large_bcs_id` (`large_repo_id`, `small_repo_id`, `large_bcs_id`),
  -- Small bcs id can map to multiple large bcs ids
  KEY `small_bcs_key` (`large_repo_id`, `small_repo_id`, `small_bcs_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `version_for_large_repo_commit` (
  `mapping_id` BIGINT NOT NULL AUTO_INCREMENT,
  `large_repo_id` INT NOT NULL,
  `large_bcs_id` BINARY(32) NOT NULL,
  `sync_map_version_name` VARCHAR(255) NOT NULL,
  PRIMARY KEY (`mapping_id`),
  UNIQUE KEY `large_repo_id_large_bcs_id` (`large_repo_id`, `large_bcs_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
