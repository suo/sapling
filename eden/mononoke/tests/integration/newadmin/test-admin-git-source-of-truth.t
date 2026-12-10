# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ setup_common_config blob_files

Nothing is recorded for a repo that is only in the config
  $ mononoke_admin git-source-of-truth -R repo show
  repo (id 0): not set
  $ mononoke_admin git-source-of-truth -R repo list

Record Mononoke, the state in which the Git server accepts pushes
  $ mononoke_admin git-source-of-truth -R repo set mononoke
  repo (id 0): not set -> mononoke
  $ mononoke_admin git-source-of-truth -R repo set mononoke
  repo (id 0): already mononoke
  $ mononoke_admin git-source-of-truth -R repo show
  repo (id 0): mononoke
  $ sqlite3 "$TESTTMP/monsql/sqlite_dbs" "SELECT repo_id, CAST(repo_name AS TEXT), CAST(source_of_truth AS TEXT) FROM git_repositories_source_of_truth"
  0|repo|mononoke

Lock the repo
  $ mononoke_admin git-source-of-truth -R repo set locked
  repo (id 0): mononoke -> locked
  $ mononoke_admin git-source-of-truth -R repo list
  repo (id 0): locked

Only the states an operator chooses between can be set
  $ mononoke_admin git-source-of-truth -R repo set reserved 2>&1 | head -1
  error: invalid value 'reserved' for '<SOURCE_OF_TRUTH>'

A row that has the name of the repo and another id, as a deleted repo leaves
behind, is reported and only replaced on request
  $ sqlite3 "$TESTTMP/monsql/sqlite_dbs" "UPDATE git_repositories_source_of_truth SET repo_id = 7"
  $ mononoke_admin git-source-of-truth -R repo show
  Error: the source of truth table has repo (id 7) where repo (id 0) is expected
  [1]
  $ mononoke_admin git-source-of-truth -R repo set mononoke
  Error: the source of truth table has repo (id 7) where repo (id 0) is expected; pass --replace-stale-row to replace it
  [1]
  $ mononoke_admin git-source-of-truth -R repo set mononoke --replace-stale-row
  replacing the row of repo (id 7), which was locked
  repo (id 0): not set -> mononoke
  $ mononoke_admin git-source-of-truth -R repo list
  repo (id 0): mononoke
