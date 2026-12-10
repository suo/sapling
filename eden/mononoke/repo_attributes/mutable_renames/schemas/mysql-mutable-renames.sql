/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-mutable-renames.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `mutable_renames` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT UNSIGNED NOT NULL,
  `dst_cs_id` VARBINARY(32) NOT NULL,
  `dst_path_hash` VARBINARY(32) NOT NULL,
  `src_cs_id` VARBINARY(32) NOT NULL,
  `src_path_hash` VARBINARY(32) NOT NULL,
  `src_unode_id` VARBINARY(32) NOT NULL,
  `is_tree` TINYINT(1) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_dst_path_hash_dst_cs_id` (`repo_id`, `dst_path_hash`, `dst_cs_id`),
  KEY `dst_cs_id` (`repo_id`, `dst_cs_id`),
  KEY `dst_path_hash` (`dst_path_hash`),
  KEY `src_path_hash` (`src_path_hash`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `mutable_renames_paths` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `path_hash` VARBINARY(32) NOT NULL,
  `path` VARBINARY(4096) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `path_hash` (`path_hash`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
