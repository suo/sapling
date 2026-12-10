-- A stand-in for local runs with an image that carries no migration tool:
-- only one table of this group, for the migration to have something to apply.
-- Not for a real deployment.
CREATE TABLE IF NOT EXISTS git_symbolic_refs (
  repo_id INT UNSIGNED NOT NULL,
  symref_name VARCHAR(512) NOT NULL,
  ref_name VARCHAR(512) NOT NULL,
  ref_type VARCHAR(32) NOT NULL DEFAULT 'branch',
  PRIMARY KEY (repo_id, symref_name)
);
