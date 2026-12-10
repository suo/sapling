/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-bonsai-globalrev-mapping.sql.
-- database: bookmarks

CREATE TABLE IF NOT EXISTS `bonsai_globalrev_mapping` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT NOT NULL,
  `bcs_id` BINARY(32) NOT NULL,
  `globalrev` BIGINT NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_bcs_id` (`repo_id`, `bcs_id`),
  UNIQUE KEY `repo_id_globalrev` (`repo_id`, `globalrev`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
