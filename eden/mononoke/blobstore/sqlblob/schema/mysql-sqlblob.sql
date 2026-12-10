/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-sqlblob.sql.
-- database: sqlblob

CREATE TABLE IF NOT EXISTS `data` (
  `id` VARCHAR(255) NOT NULL,
  `creation_time` BIGINT NOT NULL,
  `chunk_id` VARCHAR(255) NOT NULL,
  `chunk_count` INT UNSIGNED NOT NULL,
  `chunking_method` INT UNSIGNED NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- Chunks are at most 1 MiB.
CREATE TABLE IF NOT EXISTS `chunk` (
  `id` VARCHAR(255) NOT NULL,
  `creation_time` TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `chunk_num` INT UNSIGNED NOT NULL,
  `value` MEDIUMBLOB NOT NULL,
  PRIMARY KEY (`id`, `chunk_num`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `chunk_generation` (
  `id` VARCHAR(255) NOT NULL,
  `last_seen_generation` BIGINT UNSIGNED NOT NULL,
  `value_len` INT UNSIGNED NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
