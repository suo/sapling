/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-restricted-paths-manifest-ids.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `restricted_paths_manifest_ids` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT UNSIGNED NOT NULL,
  `manifest_type` VARCHAR(32) NOT NULL,
  `manifest_id` VARBINARY(32) NOT NULL,
  `path` VARBINARY(4096) NOT NULL,
  `path_hash` VARBINARY(32) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_manifest_type_manifest_id_path_hash` (`repo_id`, `manifest_type`, `manifest_id`, `path_hash`),
  UNIQUE KEY `repo_id_id` (`repo_id`, `id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
