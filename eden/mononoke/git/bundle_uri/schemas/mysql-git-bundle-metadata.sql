/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-git-bundle-metadata.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `git_bundles` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT NOT NULL,
  `bundle_handle` VARCHAR(255) NOT NULL,
  `bundle_list` BIGINT NOT NULL,
  `in_bundle_list_order` BIGINT NOT NULL,
  `bundle_fingerprint` VARCHAR(255) NOT NULL,
  `generation_start_timestamp` BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_bundle_list_in_bundle_list_order` (`repo_id`, `bundle_list`, `in_bundle_list_order`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
