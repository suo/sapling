# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ COMMIT_IDENTITY_SCHEME=3 setup_common_config blob_files
  $ REPOID=1 REPONAME=hgrepo setup_mononoke_repo_config hgrepo

A name that cannot be a branch is not stored as HEAD
  $ mononoke_admin bootstrap-repo -R repo --default-branch "../../etc"
  Error: --default-branch
  
  Caused by:
      "../../etc" is not a valid branch name
  [1]

A Git repo that is only in the config lacks what Git clients need
  $ mononoke_admin bootstrap-repo -R repo --check
  repo (id 0): HEAD: missing, source of truth: missing
  Error: repo is not bootstrapped
  [1]

The Git server serves it empty and refuses pushes
  $ mononoke_git_service
  $ cd "$TESTTMP"
  $ git_client clone -q "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" clone
  warning: You appear to have cloned an empty repository.
  $ cd clone
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qm "Add file1"
  $ git_client push -q origin HEAD:refs/heads/main
  error: remote unpack failed: Push rejected: Mononoke is not the source of truth for repo repo
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] HEAD -> main (Push rejected: Mononoke is not the source of truth for repo repo)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

Bootstrap the repos of the config. Only the Git repo needs anything, and a
second run changes nothing
  $ mononoke_admin bootstrap-repo --all-repos
  hgrepo (id 1): HG repo, nothing to do
  repo (id 0): HEAD: refs/heads/main (created), source of truth: mononoke (created)
  $ mononoke_admin bootstrap-repo --all-repos
  hgrepo (id 1): HG repo, nothing to do
  repo (id 0): HEAD: refs/heads/main, source of truth: mononoke
  $ mononoke_admin bootstrap-repo -R repo --check
  repo (id 0): HEAD: refs/heads/main, source of truth: mononoke
  $ mononoke_admin git-source-of-truth -R repo show
  repo (id 0): mononoke
  $ mononoke_admin git-symref -R repo get --symref-name HEAD
  The symbolic ref HEAD points to branch main

The running server accepts the push at once
  $ git_client push -q origin HEAD:refs/heads/main
  $ wait_for_git_bookmark_create refs/heads/main

It read the symbolic refs when it loaded the repo, so it serves HEAD once it
is restarted
  $ git_client ls-remote --quiet | cut -f2
  refs/heads/main
  $ killandwait $MONONOKE_GIT_SERVICE_PID
  $ mononoke_git_service
  $ git_client ls-remote --quiet "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" | cut -f2
  HEAD
  refs/heads/main

A clone then checks out the branch HEAD names, whatever the client's default
branch is
  $ cd "$TESTTMP"
  $ quiet git_client -c init.defaultBranch=other clone "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" clone2
  $ cd clone2
  $ git symbolic-ref HEAD
  refs/heads/main
  $ cat file1
  this is file1

A repo of another kind is prepared for Git clients on request
  $ mononoke_admin bootstrap-repo -R hgrepo --git --default-branch trunk
  hgrepo (id 1): HEAD: refs/heads/trunk (created), source of truth: mononoke (created)

A source of truth an operator chose is left alone
  $ mononoke_admin git-source-of-truth -R repo set locked
  repo (id 0): mononoke -> locked
  $ mononoke_admin bootstrap-repo -R repo
  repo (id 0): HEAD: refs/heads/main, source of truth: locked
