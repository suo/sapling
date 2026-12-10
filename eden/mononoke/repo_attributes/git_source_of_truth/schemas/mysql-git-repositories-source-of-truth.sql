/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-git-repositories-source-of-truth.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `source_of_truth_type` (
  `source_of_truth` VARCHAR(20) NOT NULL,
  `sequence` BIGINT NOT NULL,
  PRIMARY KEY (`source_of_truth`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

INSERT INTO `source_of_truth_type` (`source_of_truth`, `sequence`)
VALUES ('mononoke', 1), ('metagit', 2), ('locked', 3) AS new
ON DUPLICATE KEY UPDATE `sequence` = new.`sequence`;

-- `source_of_truth` holds a value of `source_of_truth_type`. As in SQLite, where
-- the reference is declared but not enforced, there is no foreign key.
CREATE TABLE IF NOT EXISTS `git_repositories_source_of_truth` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT NOT NULL,
  `repo_name` VARCHAR(255) NOT NULL,
  `source_of_truth` VARCHAR(20) NOT NULL DEFAULT 'locked',
  `mutation_id` BIGINT DEFAULT NULL,
  `storage_config` VARCHAR(255) DEFAULT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_idx` (`repo_id`),
  UNIQUE KEY `repo_name_idx` (`repo_name`),
  KEY `source_of_truth_idx` (`source_of_truth`),
  KEY `mutation_id_idx` (`mutation_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- Allocates repo ids. Nothing ever deletes from this table, so the counter
-- only goes up.
CREATE TABLE IF NOT EXISTS `repo_id_sequence` (
  `repo_id` INT NOT NULL AUTO_INCREMENT,
  PRIMARY KEY (`repo_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
