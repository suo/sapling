/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-hg-mutations.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `hg_mutation_changesets` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT UNSIGNED NOT NULL,
  `changeset_id` BINARY(20) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_changeset_id` (`repo_id`, `changeset_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `hg_mutation_info` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT UNSIGNED NOT NULL,
  `successor` BINARY(20) NOT NULL,
  `pred_count` BIGINT NOT NULL,
  `split_count` BIGINT NOT NULL,
  `op` VARCHAR(32) NOT NULL,
  `user` VARCHAR(512) NOT NULL,
  `timestamp` BIGINT NOT NULL,
  `tz` BIGINT NOT NULL,
  `extra` MEDIUMTEXT, -- JSON '[["key","value"],...]'
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_successor` (`repo_id`, `successor`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `hg_mutation_preds` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT UNSIGNED NOT NULL,
  `successor` BINARY(20) NOT NULL,
  `seq` BIGINT NOT NULL,
  `predecessor` BINARY(20) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_successor_seq` (`repo_id`, `successor`, `seq`),
  KEY `repo_id_predecessor` (`repo_id`, `predecessor`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `hg_mutation_splits` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT UNSIGNED NOT NULL,
  `successor` BINARY(20) NOT NULL,
  `seq` BIGINT NOT NULL,
  `split_successor` BINARY(20) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_successor_seq` (`repo_id`, `successor`, `seq`),
  KEY `repo_id_split_successor` (`repo_id`, `split_successor`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
