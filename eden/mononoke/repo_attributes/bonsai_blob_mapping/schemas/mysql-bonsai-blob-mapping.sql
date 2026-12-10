/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-bonsai-blob-mapping.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `bonsai_blob_mapping` (
  `repo_id` INT NOT NULL,
  `cs_id` VARBINARY(32) NOT NULL,
  `blob_key` VARCHAR(255) NOT NULL,
  PRIMARY KEY (`repo_id`, `cs_id`, `blob_key`),
  KEY `blob_key` (`repo_id`, `blob_key`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
