/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-long_running_request_dependencies.sql.
-- database: production

CREATE TABLE IF NOT EXISTS `long_running_request_dependencies` (
  `request_id` BIGINT NOT NULL,
  `depends_on_request_id` BIGINT NOT NULL,
  PRIMARY KEY (`request_id`, `depends_on_request_id`),
  KEY `idx_depends_on` (`depends_on_request_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
