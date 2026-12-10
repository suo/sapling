/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-git-ref-content-mapping.sql.
-- database: bookmarks

-- Maps git refs to the git trees and blobs they point to. Refs that point to
-- a commit or tag are regular Mononoke bookmarks.
CREATE TABLE IF NOT EXISTS `git_ref_content_mapping` (
  `repo_id` INT UNSIGNED NOT NULL, -- The ID of the repo for which this ref exists
  `ref_name` VARCHAR(512) NOT NULL, -- The name of the ref
  `git_hash` VARBINARY(20) NOT NULL, -- The Git hash of the object that the ref points to
  `is_tree` TINYINT(1) NOT NULL, -- Whether the object is a tree (false: a blob)
  PRIMARY KEY (`repo_id`, `ref_name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
