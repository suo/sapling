-- A stand-in for local runs with an image that carries no migration tool:
-- only one table of this group, for the migration to have something to apply.
-- Not for a real deployment.
CREATE TABLE IF NOT EXISTS git_repositories_source_of_truth (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
  repo_id INT NOT NULL,
  repo_name VARCHAR(255) NOT NULL,
  source_of_truth VARCHAR(20) NOT NULL DEFAULT 'locked',
  mutation_id BIGINT DEFAULT NULL,
  storage_config VARCHAR(255) DEFAULT NULL,
  UNIQUE KEY repo_id_idx (repo_id),
  UNIQUE KEY repo_name_idx (repo_name)
);
