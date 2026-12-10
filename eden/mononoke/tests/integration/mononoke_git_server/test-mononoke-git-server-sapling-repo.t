# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

A Sapling repo, which also derives Git data, used by Sapling and Git clients

  $ . "${TEST_FIXTURES}/library.sh"
  $ setup_common_config blob_files
  $ start_and_wait_for_mononoke_server

A repo that is only in the config can be cloned while it is empty
  $ cd "$TESTTMP"
  $ hg clone -q mono:repo sapling
  $ cd sapling
  $ echo "by sapling" > file1
  $ hg commit -Aqm "first commit"

The first push has to create its bookmark. Git serves bookmarks under heads/
as branches
  $ hg push -q -r . --to heads/main
  abort: not creating new remote bookmark
  (use --create to create a new bookmark)
  [255]
  $ hg push -q -r . --to heads/main --create

Prepare the repo for Git clients as well, then serve it to them
  $ mononoke_admin bootstrap-repo -R repo
  repo (id 0): HG repo, nothing to do
  $ mononoke_admin bootstrap-repo -R repo --git
  repo (id 0): HEAD: refs/heads/main (created), source of truth: mononoke (created)

From then on it is checked like a Git repo
  $ mononoke_admin bootstrap-repo --all-repos --check
  repo (id 0): HEAD: refs/heads/main, source of truth: mononoke
  $ mononoke_git_service
  $ cd "$TESTTMP"
  $ quiet git_client clone "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" git
  $ cd git
  $ git log --format=%s
  first commit
  $ cat file1
  by sapling

A commit pushed with Git reaches the Sapling client
  $ echo "by git" > file2
  $ git add file2
  $ first_commit="$(git rev-parse HEAD)"
  $ git commit -qm "second commit"
  $ git_client push -q origin HEAD:refs/heads/main
  $ wait_for_git_bookmark_move refs/heads/main "$first_commit"
  $ cd "$TESTTMP/sapling"
  $ wait_for_bookmark_move_away_edenapi repo heads/main "$(hg whereami)"
  $ hg pull -q -B heads/main
  $ hg update -q remote/heads/main
  $ hg log -T "{desc}\n"
  second commit
  first commit
  $ cat file2
  by git

and one pushed with Sapling reaches the Git client
  $ echo "by sapling again" > file3
  $ hg commit -Aqm "third commit"
  $ hg push -q -r . --to heads/main
  $ cd "$TESTTMP/git"
  $ wait_for_git_bookmark_move refs/heads/main "$(git rev-parse HEAD)"
  $ quiet git_client pull origin main
  $ git log --format=%s
  third commit
  second commit
  first commit
