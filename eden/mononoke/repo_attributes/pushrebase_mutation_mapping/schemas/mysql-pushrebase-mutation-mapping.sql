/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-pushrebase-mutation-mapping.sql.
-- database: bookmarks

CREATE TABLE IF NOT EXISTS `pushrebase_mutation_mapping` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT NOT NULL,
  `predecessor_bcs_id` BINARY(32) NOT NULL,
  `successor_bcs_id` BINARY(32) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `repo_successor_key` (`repo_id`, `successor_bcs_id`),
  KEY `repo_predecessor_key` (`repo_id`, `predecessor_bcs_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
