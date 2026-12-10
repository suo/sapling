/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

-- MySQL 8 schema for the tables in sqlite-commit-graph.sql.
-- database: commit_graph

CREATE TABLE IF NOT EXISTS `commit_graph_edges` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `repo_id` INT NOT NULL,
  `cs_id` VARBINARY(32) NOT NULL,
  `gen` BIGINT NOT NULL,
  `subtree_source_gen` BIGINT NOT NULL,
  `skip_tree_depth` BIGINT NOT NULL,
  `p1_linear_depth` BIGINT NOT NULL,
  `subtree_source_depth` BIGINT NOT NULL,
  `parent_count` BIGINT NOT NULL,
  `subtree_source_count` BIGINT NOT NULL,
  `p1_parent` BIGINT DEFAULT NULL,
  `merge_ancestor` BIGINT DEFAULT NULL,
  `skip_tree_parent` BIGINT DEFAULT NULL,
  `skip_tree_skew_ancestor` BIGINT DEFAULT NULL,
  `p1_linear_skew_ancestor` BIGINT DEFAULT NULL,
  `subtree_or_merge_ancestor` BIGINT DEFAULT NULL,
  `subtree_source_parent` BIGINT DEFAULT NULL,
  `subtree_source_skew_ancestor` BIGINT DEFAULT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `repo_id_cs_id` (`repo_id`, `cs_id`),
  KEY `repo_id_id` (`repo_id`, `id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `commit_graph_merge_parents` (
  `id` BIGINT NOT NULL,
  `parent_num` BIGINT NOT NULL,
  `parent` BIGINT NOT NULL,
  `repo_id` INT NOT NULL,
  PRIMARY KEY (`id`, `parent_num`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;

CREATE TABLE IF NOT EXISTS `commit_graph_subtree_sources` (
  `id` BIGINT NOT NULL,
  `subtree_source_num` BIGINT NOT NULL,
  `subtree_source` BIGINT NOT NULL,
  `repo_id` INT NOT NULL,
  PRIMARY KEY (`id`, `subtree_source_num`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin;
