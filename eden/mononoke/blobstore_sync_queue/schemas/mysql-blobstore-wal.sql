/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-blobstore-wal.sql.
-- database: blobstore_wal
--
-- SQLite declares `blobstore_key` without a length.
-- parity: width blobstore_write_ahead_log.blobstore_key

CREATE TABLE IF NOT EXISTS `blobstore_write_ahead_log` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `blobstore_key` VARCHAR(512) NOT NULL,
  `timestamp` BIGINT NOT NULL, -- time the blob was added to the queue
  `multiplex_id` INT NOT NULL,
  `blob_size` BIGINT NOT NULL,
  `retry_count` INT NOT NULL,
  PRIMARY KEY (`id`),
  KEY `multiplex_id_timestamp` (`multiplex_id`, `timestamp`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
