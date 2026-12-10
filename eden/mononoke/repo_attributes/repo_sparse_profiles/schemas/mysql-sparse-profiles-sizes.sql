/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-sparse-profiles-sizes.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `sparse_profiles_sizes` (
  `cs_id` VARBINARY(32) NOT NULL,
  `profile_name` VARCHAR(512) NOT NULL,
  `size` BIGINT UNSIGNED NOT NULL,
  PRIMARY KEY (`cs_id`, `profile_name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
