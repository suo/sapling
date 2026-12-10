/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-deletion-log.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `deletion_plan` (
  `repo_id` INT NOT NULL,
  `cs_id` VARBINARY(32) NOT NULL,
  `blob_key` VARCHAR(255) NOT NULL,
  `reason` VARCHAR(64) NOT NULL,
  `stage` VARCHAR(10) NOT NULL,
  `timestamp` BIGINT NOT NULL,
  PRIMARY KEY (`repo_id`, `cs_id`, `blob_key`, `reason`),
  KEY `repo_id_reason` (`repo_id`, `reason`),
  KEY `reason` (`reason`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
