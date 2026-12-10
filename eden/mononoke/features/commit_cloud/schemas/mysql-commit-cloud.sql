/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-commit-cloud.sql.
-- database: production
--
-- The MySQL queries use names that differ from the SQLite schema, and read and
-- write `history.timestamp` and `versions.timestamp` as datetimes
-- (FROM_UNIXTIME / UNIX_TIMESTAMP).
-- parity: rename table workspacebookmarks bookmarks
-- parity: rename column workspacebookmarks.commit node
-- parity: rename column heads.commit node
-- parity: rename column remotebookmarks.commit node
-- parity: rename column snapshots.commit node
-- parity: type history.timestamp
-- parity: type versions.timestamp
-- parity: width bookmarks.node
-- parity: width heads.node
-- parity: width remotebookmarks.node
-- parity: width snapshots.node
-- parity: width checkoutlocations.commit

-- Workspace and repo names are byte strings here: as utf8mb4 text the
-- composite keys would exceed InnoDB's 3072-byte index limit.
-- Commits are stored as 40 hex digits, which SQLite's VARBINARY(32) does not
-- enforce.

-- bookmarks
-- Contains the set of bookmarks for each workspace
CREATE TABLE IF NOT EXISTS `bookmarks` (
  `reponame` VARBINARY(255) NOT NULL,
  `workspace` VARBINARY(255) NOT NULL,
  `name` VARBINARY(512) NOT NULL,
  `node` VARBINARY(40) NOT NULL,
  PRIMARY KEY (`reponame`, `workspace`, `name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- checkout locations
-- Contains the checkout locations
CREATE TABLE IF NOT EXISTS `checkoutlocations` (
  `reponame` VARBINARY(255) NOT NULL,
  `workspace` VARBINARY(255) NOT NULL,
  `hostname` VARBINARY(255) NOT NULL,
  `commit` VARBINARY(40) NOT NULL,
  `checkout_path` VARBINARY(255) NOT NULL,
  `shared_path` VARBINARY(255) NOT NULL,
  `timestamp` BIGINT NOT NULL,
  `unixname` VARBINARY(255) NOT NULL,
  PRIMARY KEY (`reponame`, `workspace`, `hostname`, `checkout_path`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- heads
-- Contains the set of heads for each workspace
-- `author_date` is unix seconds, signed so pre-1970 dates stay in the past, and nullable
-- because NULL means "not yet backfilled".
CREATE TABLE IF NOT EXISTS `heads` (
  `reponame` VARBINARY(255) NOT NULL,
  `workspace` VARBINARY(255) NOT NULL,
  `node` VARBINARY(40) NOT NULL,
  `author_date` BIGINT DEFAULT NULL,
  `seq` BIGINT NOT NULL AUTO_INCREMENT,
  PRIMARY KEY (`seq`),
  UNIQUE KEY `reponame_workspace_node` (`reponame`, `workspace`, `node`),
  KEY `reponame_node` (`reponame`, `node`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- history
-- Stores historical versions of a workspace
CREATE TABLE IF NOT EXISTS `history` (
  `reponame` VARBINARY(255) NOT NULL,
  `workspace` VARBINARY(255) NOT NULL,
  `version` BIGINT NOT NULL,
  `timestamp` DATETIME NOT NULL,
  `heads` MEDIUMBLOB NOT NULL,
  `bookmarks` MEDIUMBLOB NOT NULL,
  `remotebookmarks` MEDIUMBLOB NOT NULL,
  PRIMARY KEY (`reponame`, `workspace`, `version`),
  KEY `reponame_workspace_timestamp` (`reponame`, `workspace`, `timestamp`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- remotebookmarks
-- Contains the set of remotebookmarks for each workspace
CREATE TABLE IF NOT EXISTS `remotebookmarks` (
  `reponame` VARBINARY(255) NOT NULL,
  `workspace` VARBINARY(255) NOT NULL,
  `remote` VARBINARY(255) NOT NULL,
  `name` VARBINARY(512) NOT NULL,
  `node` VARBINARY(40) NOT NULL,
  PRIMARY KEY (`reponame`, `workspace`, `remote`, `name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- snapshots
-- Contains the set of snapshots for each workspace
CREATE TABLE IF NOT EXISTS `snapshots` (
  `reponame` VARBINARY(255) NOT NULL,
  `workspace` VARBINARY(255) NOT NULL,
  `node` VARBINARY(40) NOT NULL,
  `seq` BIGINT NOT NULL AUTO_INCREMENT,
  PRIMARY KEY (`seq`),
  UNIQUE KEY `reponame_workspace_node` (`reponame`, `workspace`, `node`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

-- versions
-- Contains the latest version number of a workspace.
CREATE TABLE IF NOT EXISTS `versions` (
  `reponame` VARBINARY(255) NOT NULL,
  `workspace` VARBINARY(255) NOT NULL,
  `version` BIGINT NOT NULL,
  `timestamp` DATETIME DEFAULT NULL,
  `archived` TINYINT(1) DEFAULT 0,
  PRIMARY KEY (`reponame`, `workspace`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
