/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-ephemeral-commits.sql.
-- database: ephemeral_commits

CREATE TABLE IF NOT EXISTS `ephemeral_commits` (
  `repo_id` INT NOT NULL,
  `bcs_id` BINARY(32) NOT NULL,
  `hg_cs_id` BINARY(20) NOT NULL,
  `created_at` BIGINT NOT NULL,
  `expires_at` BIGINT NOT NULL,
  PRIMARY KEY (`repo_id`, `bcs_id`),
  UNIQUE KEY `repo_id_hg_cs_id` (`repo_id`, `hg_cs_id`),
  KEY `repo_expires_at` (`repo_id`, `expires_at`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
