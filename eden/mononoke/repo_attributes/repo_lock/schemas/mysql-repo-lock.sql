/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-repo-lock.sql.
-- database: bookmarks

CREATE TABLE IF NOT EXISTS `repo_lock` (
  `repo_id` INT NOT NULL,
  `state` BIGINT NOT NULL,
  `reason` VARCHAR(255) DEFAULT NULL,
  PRIMARY KEY (`repo_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
