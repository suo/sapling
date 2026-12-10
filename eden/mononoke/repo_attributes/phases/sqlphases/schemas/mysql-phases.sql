/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-phases.sql.
-- database: production
--
-- `phase` is TEXT in SQLite and one of two fixed words.
-- parity: width phases.phase

CREATE TABLE IF NOT EXISTS `phases` (
  `repo_id` INT NOT NULL,
  `cs_id` VARBINARY(32) NOT NULL,
  `phase` VARCHAR(32) NOT NULL, -- 'Public' or 'Draft'
  PRIMARY KEY (`repo_id`, `cs_id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
