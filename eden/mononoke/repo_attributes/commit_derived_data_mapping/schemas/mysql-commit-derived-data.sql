/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-commit-derived-data.sql.
-- database: commit_derived_data_mapping

CREATE TABLE IF NOT EXISTS `commit_derived_data` (
  `repo_id` INT NOT NULL,
  `cs_id` VARBINARY(32) NOT NULL,
  `derived_data_type` INT NOT NULL,
  `derived_data_version` INT NOT NULL,
  `derived_value` VARBINARY(32) NOT NULL,
  PRIMARY KEY (`repo_id`, `cs_id`, `derived_data_type`, `derived_data_version`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
