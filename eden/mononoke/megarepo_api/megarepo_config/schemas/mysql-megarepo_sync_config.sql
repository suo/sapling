/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-megarepo_sync_config.sql.
-- database: production
-- parity: prefix-index megarepo_sync_config.target_and_version

CREATE TABLE IF NOT EXISTS `megarepo_sync_config` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT NOT NULL,
  `bookmark` VARCHAR(512) NOT NULL,
  `version` VARCHAR(512) NOT NULL,
  `serialized_config` MEDIUMTEXT NOT NULL,
  PRIMARY KEY (`id`),
  -- Prefixes keep the key under InnoDB's 3072-byte index limit.
  KEY `target_and_version` (`repo_id`, `bookmark`(255), `version`(255))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
