/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-long_running_requests_queue.sql.
-- database: production

-- Timestamps are nanoseconds since the epoch.
CREATE TABLE IF NOT EXISTS `long_running_request_queue` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT DEFAULT NULL,
  `bookmark` VARCHAR(512) DEFAULT NULL,
  `request_type` VARCHAR(255) NOT NULL,
  `args_blobstore_key` VARCHAR(255) NOT NULL,
  `result_blobstore_key` VARCHAR(255) DEFAULT NULL,
  `created_at` BIGINT NOT NULL,
  `started_processing_at` BIGINT DEFAULT NULL,
  `inprogress_last_updated_at` BIGINT DEFAULT NULL,
  `ready_at` BIGINT DEFAULT NULL,
  `polled_at` BIGINT DEFAULT NULL,
  `status` VARCHAR(32) NOT NULL, -- 'new', 'inprogress', 'ready', 'polled' or 'failed'
  `claimed_by` VARCHAR(255) DEFAULT NULL,
  `num_retries` TINYINT UNSIGNED DEFAULT NULL,
  `failed_at` BIGINT DEFAULT NULL,
  `root_request_id` BIGINT DEFAULT NULL,
  `created_by` VARCHAR(255) DEFAULT NULL,
  PRIMARY KEY (`id`),
  KEY `request_status` (`status`, `request_type`),
  KEY `request_creation` (`created_at`),
  KEY `request_dequeue` (`status`, `repo_id`, `created_at`),
  KEY `abandoned_request_index` (`repo_id`, `status`, `inprogress_last_updated_at`),
  KEY `abandoned_request_index_any` (`status`, `inprogress_last_updated_at`),
  KEY `list_requests` (`status`, `repo_id`, `inprogress_last_updated_at`, `created_at`),
  KEY `list_requests_any` (`status`, `inprogress_last_updated_at`, `created_at`),
  UNIQUE KEY `root_request_dedupe` (`root_request_id`, `request_type`, `repo_id`, `args_blobstore_key`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
