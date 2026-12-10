/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-megarepo-mapping.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `megarepo_changeset_mapping` (
  `mapping_id` BIGINT NOT NULL AUTO_INCREMENT,
  `source_name` VARCHAR(255) NOT NULL,
  `target_repo_id` INT NOT NULL,
  `target_bookmark` VARCHAR(512) NOT NULL,
  `source_bcs_id` BINARY(32) NOT NULL,
  `target_bcs_id` BINARY(32) NOT NULL,
  `sync_config_version` VARCHAR(255) DEFAULT NULL,
  PRIMARY KEY (`mapping_id`),
  UNIQUE KEY `target_repo_id_target_bookmark_target_bcs_id` (`target_repo_id`, `target_bookmark`, `target_bcs_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
