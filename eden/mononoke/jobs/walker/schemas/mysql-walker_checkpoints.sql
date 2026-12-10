/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-walker_checkpoints.sql.
-- database: production
--
-- SQLite declares these keys UNIQUE; here they are the primary keys, so that
-- every table has one.
-- parity: primary-key walker_checkpoints
-- parity: primary-key walker_checkpoints_v2

CREATE TABLE IF NOT EXISTS `walker_checkpoints` (
  `repo_id` INT NOT NULL,
  `checkpoint_name` VARCHAR(255) NOT NULL,
  `lower_bound` BIGINT NOT NULL,
  `upper_bound` BIGINT NOT NULL,
  `create_timestamp` BIGINT NOT NULL,
  `update_timestamp` BIGINT NOT NULL,
  `update_run_number` BIGINT NOT NULL,
  `update_chunk_number` BIGINT NOT NULL,
  `last_finish_timestamp` BIGINT DEFAULT NULL,
  `last_finish_run_number` BIGINT DEFAULT NULL,
  `last_finish_chunk_number` BIGINT DEFAULT NULL,
  PRIMARY KEY (`repo_id`, `checkpoint_name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `walker_checkpoints_v2` (
  `repo_id` INT NOT NULL,
  `checkpoint_name` VARCHAR(255) NOT NULL,
  `lower_bound` BIGINT NOT NULL,
  `upper_bound` BIGINT NOT NULL,
  `create_timestamp` BIGINT NOT NULL,
  `update_timestamp` BIGINT NOT NULL,
  `update_run_number` BIGINT NOT NULL,
  `update_chunk_number` BIGINT NOT NULL,
  `last_finish_timestamp` BIGINT DEFAULT NULL,
  `last_finish_run_number` BIGINT DEFAULT NULL,
  `last_finish_chunk_number` BIGINT DEFAULT NULL,
  PRIMARY KEY (`repo_id`, `checkpoint_name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
