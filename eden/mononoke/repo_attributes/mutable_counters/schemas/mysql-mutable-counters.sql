/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-mutable-counters.sql.
-- database: bookmarks

CREATE TABLE IF NOT EXISTS `mutable_counters` (
  `repo_id` INT UNSIGNED NOT NULL,
  `name` VARCHAR(640) NOT NULL,
  `value` BIGINT NOT NULL,
  PRIMARY KEY (`repo_id`, `name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
