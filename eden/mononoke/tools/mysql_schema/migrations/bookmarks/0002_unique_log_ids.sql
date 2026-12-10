/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- Update log ids are unique within a repository (see mysql-bookmarks.sql).
-- The statement fails with a duplicate entry if concurrent writers already
-- stored the same id twice; those rows have to be renumbered by hand first.

ALTER TABLE `bookmarks_update_log`
  DROP KEY `repo_id_id`,
  ADD UNIQUE KEY `repo_id_id` (`repo_id`, `id`);
