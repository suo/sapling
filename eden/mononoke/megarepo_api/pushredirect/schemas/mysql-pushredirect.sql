/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-pushredirect.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `pushredirect` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT NOT NULL,
  `draft_push` TINYINT(1) NOT NULL DEFAULT 0,
  `public_push` TINYINT(1) NOT NULL DEFAULT 0,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id` (`repo_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
