/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-ephemeral-blobstore.sql.
-- database: ephemeral_blobstore

CREATE TABLE IF NOT EXISTS `ephemeral_bubbles` (
  `id` BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  `created_at` BIGINT NOT NULL,
  `expires_at` BIGINT NOT NULL,
  `expired` TINYINT(1) NOT NULL DEFAULT 0,
  `owner_identity` VARCHAR(255) DEFAULT NULL,
  `is_ttl_bubble` TINYINT(1) NOT NULL DEFAULT 0,
  PRIMARY KEY (`id`),
  KEY `expires` (`is_ttl_bubble`, `expires_at`, `id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `ephemeral_bubble_changeset_mapping` (
  `repo_id` INT NOT NULL,
  `cs_id` BINARY(32) NOT NULL,
  `bubble_id` BIGINT UNSIGNED NOT NULL,
  `gen` BIGINT NOT NULL,
  PRIMARY KEY (`repo_id`, `bubble_id`, `cs_id`),
  KEY `repo_id_cs_id` (`repo_id`, `cs_id`),
  KEY `bubble_id` (`bubble_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `ephemeral_bubble_changeset_parents` (
  `repo_id` INT NOT NULL,
  `bubble_id` BIGINT UNSIGNED NOT NULL,
  `cs_id` BINARY(32) NOT NULL,
  `parent_index` INT NOT NULL,
  `parent_cs_id` BINARY(32) NOT NULL,
  PRIMARY KEY (`repo_id`, `bubble_id`, `cs_id`, `parent_index`),
  KEY `bubble_id` (`bubble_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `ephemeral_bubble_labels` (
  `bubble_id` BIGINT UNSIGNED NOT NULL,
  `label` VARCHAR(255) NOT NULL,
  PRIMARY KEY (`bubble_id`, `label`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `ephemeral_bubble_hg_mapping` (
  `repo_id` INT NOT NULL,
  `hg_cs_id` BINARY(20) NOT NULL,
  `bubble_id` BIGINT UNSIGNED NOT NULL,
  `bcs_id` BINARY(32) NOT NULL,
  PRIMARY KEY (`repo_id`, `hg_cs_id`),
  UNIQUE KEY `repo_id_bcs_id` (`repo_id`, `bcs_id`),
  KEY `bubble_id` (`bubble_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
