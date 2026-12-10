/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-enabled-derived-data-types.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `enabled_derived_data_types` (
  `repo_id` INT NOT NULL,
  `derived_data_type` VARCHAR(255) NOT NULL,
  `root_request_id` BIGINT DEFAULT NULL,
  PRIMARY KEY (`repo_id`, `derived_data_type`),
  -- "Repos with a given type enabled"; `repo_id` last makes it an index-only scan.
  KEY `derived_data_type_repo_id_idx` (`derived_data_type`, `repo_id`),
  -- "Repos enabled by a given campaign" (WHERE root_request_id = ?).
  KEY `root_request_id_repo_id_idx` (`root_request_id`, `repo_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
