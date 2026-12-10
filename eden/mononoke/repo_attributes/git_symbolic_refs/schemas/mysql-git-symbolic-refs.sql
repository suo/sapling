/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-git-symbolic-refs.sql.
-- database: bookmarks

-- Symbolic refs (symrefs) of a repo. A symref points to another ref of the
-- repository instead of a commit; HEAD is an example.
CREATE TABLE IF NOT EXISTS `git_symbolic_refs` (
  `repo_id` INT UNSIGNED NOT NULL, -- The ID of the repo for which this symref exists
  `symref_name` VARCHAR(512) NOT NULL, -- The name of the symref
  `ref_name` VARCHAR(512) NOT NULL, -- The name of the ref that is pointed to by the symref
  `ref_type` VARCHAR(32) NOT NULL DEFAULT 'branch', -- 'branch' or 'tag'
  PRIMARY KEY (`repo_id`, `symref_name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
