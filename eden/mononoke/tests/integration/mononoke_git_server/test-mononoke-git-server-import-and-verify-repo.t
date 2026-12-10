# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ COMMIT_IDENTITY_SCHEME=3 setup_common_config blob_files
  $ REPOID=1 REPONAME=empty setup_mononoke_repo_config empty

A git that reaches the Git server of this test, for the tools that run git
  $ cat > "$TESTTMP/git_client.sh" << EOF
  > #!/bin/sh
  > exec git -c http.sslCAInfo="$TEST_CERTDIR/root-ca.crt" -c http.sslCert="$TEST_CERTDIR/client0.crt" -c http.sslKey="$TEST_CERTDIR/client0.key" "\$@"
  > EOF
  $ chmod +x "$TESTTMP/git_client.sh"

The Git server takes a moment to see what other tools wrote
  $ function wait_for_served {
  >   for _ in $(seq 120); do
  >     [[ "$(git_client ls-remote --quiet "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" "$1" | cut -f1)" == "$2" ]] && return
  >     sleep 0.5
  >   done
  >   echo "the Git server never served $1 at $2"
  > }

The repo lifecycle tool, with the config flags of this test and without the
time and memory it reports for each stage
  $ function mononoke_repo {
  >   render_mononoke_config
  >   GLOG_minloglevel=5 python3 "$TEST_FIXTURES/../../tools/repo_lifecycle/mononoke_repo.py" \
  >     "${CACHE_ARGS[@]}" "${COMMON_ARGS[@]}" --config-tier "$MONONOKE_CONFIG_TIER" "$@" 2>&1 \
  >     | sed -E 's/ ok in [0-9.]+s(, peak [0-9]+ MiB)?/ ok/' | grep -v '\] \.\.\.$'
  >   return "${PIPESTATUS[0]}"
  > }

A Git repository with two branches, a lightweight tag and an annotated tag
  $ GIT_REPO="$TESTTMP/source"
  $ git init -q -b trunk "$GIT_REPO"
  $ cd "$GIT_REPO"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qm "Add file1"
  $ git tag light
  $ git branch side
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qm "Add file2"
  $ git tag -a -m "first release" v1
  $ cd "$TESTTMP"

A source with paths that differ only by case is refused before anything is
imported: the repo would refuse its refs once the commits are in
  $ git init -q -b trunk "$TESTTMP/conflicting"
  $ cd "$TESTTMP/conflicting"
  $ mkdir docs Docs
  $ echo "one" > docs/guide
  $ echo "two" > Docs/other
  $ git add docs Docs
  $ git commit -qm "Two directories that differ by case"
  $ cd "$TESTTMP"
  $ mononoke_repo import-git --repo repo --source "$TESTTMP/conflicting" --work-dir "$TESTTMP/import-conflicting"
  [fetch] ok: 1 commits, 1 refs (0 tags), HEAD refs/heads/trunk
  FAILED check: commit * of the source has both 'docs' and 'Docs', which differ only by case. repo refuses refs on such commits. To import them, set pushrebase.casefolding_check to false in the repo's config, or list the paths in pushrebase.casefolding_check_excluded_paths and pass --no-case-check (glob)
  [1]

The repo was prepared the usual way, so it is empty and accepts pushes, and
the Git server has loaded it
  $ mononoke_admin bootstrap-repo -R repo
  repo (id 0): HEAD: refs/heads/main (created), source of truth: mononoke (created)
  $ mononoke_git_service

Credentials for the clone, given the ways an operator might
  $ function set_clone_args {
  >   CLONE_ARGS=(--clone-url "${MONONOKE_GIT_SERVICE_BASE_URL/:\/\//://deploy:CLONESECRET456@}/repo.git"
  >     --git-config "http.sslCAInfo=$TEST_CERTDIR/root-ca.crt"
  >     --git-config "http.sslCert=$TEST_CERTDIR/client0.crt"
  >     --git-config "http.sslKey=$TEST_CERTDIR/client0.key"
  >     --git-config "http.extraHeader=X-Planted: HDRSECRET789")
  > }
  $ set_clone_args

Import the repository as a mirror. The repo is locked while its refs are
set and gets the refs and the HEAD of the source. The Git server still
serves the HEAD it loaded, which the clone at the end finds out
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" --mirror "${CLONE_ARGS[@]}" > "$TESTTMP/import.out"
  [1]
  $ grep -v "^ " "$TESTTMP/import.out"
  note: the user name and password in --clone-url can be seen in the process list of this machine; --clone-user and --clone-password-file keep them out of it
  [fetch] ok: 2 commits, 4 refs (2 tags), HEAD refs/heads/trunk
  [check] ok: source of truth: mononoke, locked for the import, no paths that differ only by case; refs: 4 new, 0 moved forward, 0 not fast-forward, 0 missing from the source, 0 unchanged
  repo does not interpret LFS pointers: pointer files are imported as plain files
  [import] ok
  [config] ok: git repo
  [derive] ok
  [derived] ok: * types derived for every bookmark and its history, * read back (glob)
  [walk] ok: * nodes loaded (glob)
  [git-bundle] ok: bundle of * bytes unpacks and passes fsck (glob)
  [compare] ok: 4 refs and 7 objects identical
  FAILED clone: https://localhost:$LOCAL_PORT/repos/git/ro/repo.git serves HEAD as no symbolic ref, repo has refs/heads/trunk: the Git servers loaded the repo before its HEAD changed. Restart them, or set the JustKnob scm/mononoke:disable_git_symbolic_refs_caching to true, and run again
  This run changed 5 refs of repo before it failed:
  repo accepted pushes before this run and stays locked. Run the import again to finish it, or reopen the repo as it is with `admin git-source-of-truth -R repo set mononoke`
  $ mononoke_admin bootstrap-repo -R repo --check --git-server-url "$MONONOKE_GIT_SERVICE_BASE_URL" --git-command-path "$TESTTMP/git_client.sh"
  repo (id 0): HEAD: refs/heads/trunk, source of truth: locked
  Error: repo https://localhost:$LOCAL_PORT/repos/git/ro/repo.git serves HEAD as no symbolic ref, the repo has refs/heads/trunk: the Git servers loaded the repo before its HEAD changed. Restart them, or set the JustKnob scm/mononoke:disable_git_symbolic_refs_caching to true
  [1]

Once the Git server is restarted the same command passes
  $ killandwait $MONONOKE_GIT_SERVICE_PID
  $ mononoke_git_service
  $ set_clone_args
  $ mononoke_admin bootstrap-repo -R repo --check --git-server-url "$MONONOKE_GIT_SERVICE_BASE_URL" --git-command-path "$TESTTMP/git_client.sh"
  repo (id 0): HEAD: refs/heads/trunk, source of truth: locked
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" --mirror "${CLONE_ARGS[@]}" | grep -E "check|clone|closed|PASSED"
  note: the user name and password in --clone-url can be seen in the process list of this machine; --clone-user and --clone-password-file keep them out of it
  [check] ok: source of truth: locked, no paths that differ only by case; refs: 0 new, 0 moved forward, 0 not fast-forward, 0 missing from the source, 4 unchanged
  [clone] ok: 4 refs and 7 objects identical
  repo is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R repo set mononoke`
  PASSED import-git
  $ mononoke_admin bookmarks -R repo list | cut -d' ' -f2
  heads/side
  heads/trunk
  tags/light
  tags/v1

Nothing the two runs printed or wrote holds the password or the header, and
what they wrote is private
  $ grep -rl -e CLONESECRET456 -e HDRSECRET789 -e "deploy:" "$TESTTMP/import-repo" "$TESTTMP/import.out"
  [1]
  $ grep -c "https://\*\*\*@localhost" "$TESTTMP/import-repo/report.json"
  1
  $ find "$TESTTMP/import-repo" -perm /077 | head -3
  $ stat -c %a "$TESTTMP/import-repo" "$TESTTMP/import-repo/report.json" "$TESTTMP/import-repo/logs/fetch.log"
  700
  600
  600

The source moves on: a new commit, a new tag and a deleted branch. An import
does not delete a ref of the repo unless it is told to
  $ cd "$GIT_REPO"
  $ echo "this is file3" > file3
  $ git add file3
  $ git commit -qm "Add file3"
  $ echo "this is file5" > file5
  $ git add file5
  $ git commit -qm "Add file5"
  $ git tag -a -m "second release" v2
  $ git branch -q -D side
  $ cd "$TESTTMP"
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO"
  [fetch] ok: 4 commits, 4 refs (3 tags), HEAD refs/heads/trunk
  FAILED check: repo has 1 refs that the source does not have:
      refs/heads/side: * -> deleted (glob)
  Pass --keep-missing-refs to keep them, or --delete-missing-refs to delete them
  Nothing was changed
  [1]
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" --delete-missing-refs | grep -E "check|deleting|    refs/|compare|open|PASSED"
  [check] ok: source of truth: locked, no paths that differ only by case; refs: 1 new, 1 moved forward, 0 not fast-forward, 1 missing from the source, 2 unchanged
  deleting refs the source does not have:
      refs/heads/side: * -> deleted (glob)
  [compare] ok: 4 refs and 14 objects identical
  [open] ok: source of truth: mononoke
  PASSED import-git
  $ mononoke_admin bookmarks -R repo list | cut -d' ' -f2
  heads/trunk
  tags/light
  tags/v1
  tags/v2

The repo is in use now: someone pushes a commit and a new branch
  $ wait_for_served refs/heads/trunk "$(git -C "$GIT_REPO" rev-parse HEAD)"
  $ quiet git_client clone "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" "$TESTTMP/user"
  $ cd "$TESTTMP/user"
  $ echo "by a user" > file4
  $ git add file4
  $ git commit -qm "Add file4"
  $ git_client push -q origin HEAD:refs/heads/trunk HEAD:refs/heads/team-work
  $ wait_for_served refs/heads/team-work "$(git rev-parse HEAD)"
  $ wait_for_served refs/heads/trunk "$(git rev-parse HEAD)"
  $ cd "$TESTTMP"
  $ git_client ls-remote --quiet "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" | cut -f2 > "$TESTTMP/refs-in-use"

Importing the source again would take both away. It is refused, whatever the
source of truth says, and the repo is as it was
  $ mononoke_admin git-source-of-truth -R repo set locked
  repo (id 0): mononoke -> locked
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" | tail -n +2
  FAILED check: the import would move 1 refs of repo to commits that do not contain the commits they are on, which would then be on no ref:
      refs/heads/trunk: * -> * (glob)
  Pass --allow-non-fast-forward to move them
  repo has 1 refs that the source does not have:
      refs/heads/team-work: * -> deleted (glob)
  Pass --keep-missing-refs to keep them, or --delete-missing-refs to delete them
  Nothing was changed
  $ mononoke_admin git-source-of-truth -R repo set mononoke
  repo (id 0): locked -> mononoke
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" --keep-missing-refs | tail -n +2
  FAILED check: the import would move 1 refs of repo to commits that do not contain the commits they are on, which would then be on no ref:
      refs/heads/trunk: * -> * (glob)
  Pass --allow-non-fast-forward to move them
  Nothing was changed
  $ mononoke_admin git-source-of-truth -R repo show
  repo (id 0): mononoke
  $ git_client ls-remote --quiet "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" | cut -f2 | diff - "$TESTTMP/refs-in-use"
  $ git_client ls-remote --quiet "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" refs/heads/trunk | cut -f1 | diff - <(git -C "$TESTTMP/user" rev-parse HEAD)

An import that is told to does both, and its report names what was lost
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" --allow-non-fast-forward --delete-missing-refs | grep -E "check|moving|deleting|    refs/|PASSED"
  [check] ok: source of truth: mononoke, locked for the import, no paths that differ only by case; refs: 0 new, 0 moved forward, 1 not fast-forward, 1 missing from the source, 3 unchanged
  moving refs that are not fast-forward:
      refs/heads/trunk: * -> * (glob)
  deleting refs the source does not have:
      refs/heads/team-work: * -> deleted (glob)
  PASSED import-git
  $ jq -r '.refs | (.rewound[], .deleted[]) | .ref' "$TESTTMP/import-repo/report.json"
  refs/heads/trunk
  refs/heads/team-work
  $ jq -r '.refs.rewound[0].from' "$TESTTMP/import-repo/report.json" | diff - <(git -C "$TESTTMP/user" rev-parse HEAD)

The stored data is complete, and the refs are the expected ones
  $ git -C "$GIT_REPO" for-each-ref --format="%(objectname) %(refname)" > "$TESTTMP/expected-refs"
  $ mononoke_repo verify --repo repo --expected-refs "$TESTTMP/expected-refs"
  [config] ok: git repo
  [derive] ok
  [derived] ok: * types derived for every bookmark and its history, * read back (glob)
  [walk] ok: * nodes loaded (glob)
  [git-bundle] ok: bundle of * bytes unpacks and passes fsck (glob)
  [refs] ok: 4 refs as expected
  PASSED verify
  $ sed -i 's/refs\/tags\/v2/refs\/tags\/v3/' "$TESTTMP/expected-refs"
  $ mononoke_repo verify --repo repo --expected-refs "$TESTTMP/expected-refs" | tail -n 3
  FAILED refs: the repo does not have the expected refs:
      refs/tags/v2: expected absent, found * (glob)
      refs/tags/v3: expected *, found absent (glob)

A repo without bookmarks does not pass unless it is meant to be empty
  $ mononoke_repo verify --repo empty
  [config] ok: non-git repo
  FAILED config: empty has no bookmarks, so nothing in it can be verified. Pass --allow-empty if it is meant to be empty
  [1]
  $ mononoke_repo verify --repo empty --allow-empty
  [config] ok: non-git repo
  empty has no bookmarks: nothing to verify
  PASSED verify

Verification fails once a file's content is gone from the blobstore
  $ CONTENT_BLOB="$(ls "$TESTTMP"/blobstore/blobs/blob-repo0000.content.blake2.* | head -1)"
  $ mv "$CONTENT_BLOB" "$TESTTMP/held-blob"
  $ mononoke_repo verify --repo repo > "$TESTTMP/verify.out"
  [1]
  $ grep -E "^(FAILED|PASSED)|is missing" "$TESTTMP/verify.out"
  FAILED walk: walker exited with 1
      *is missing (glob)
  $ mv "$TESTTMP/held-blob" "$CONTENT_BLOB"

once a commit's Git object is gone, which only the bundle reads
  $ COMMIT_BLOB="$TESTTMP/blobstore/blobs/blob-repo0000.git_object.$(git -C "$GIT_REPO" rev-parse HEAD)"
  $ mv "$COMMIT_BLOB" "$TESTTMP/held-blob"
  $ mononoke_repo verify --repo repo > "$TESTTMP/verify.out"
  [1]
  $ grep -E "^(FAILED|PASSED)" "$TESTTMP/verify.out"
  FAILED git-bundle: admin exited with 1
  $ mv "$TESTTMP/held-blob" "$COMMIT_BLOB"

and once derived data that is recorded as derived is gone: here the root
directory of a bookmark, of a type the walker does not read
  $ FSNODE="$(mononoke_admin derived-data -R repo fetch -T fsnodes -B heads/trunk | grep -o "[0-9a-f]\{64\}" | tail -1)"
  $ FSNODE_BLOB="$TESTTMP/blobstore/blobs/blob-repo0000.fsnode.blake2.$FSNODE"
  $ mv "$FSNODE_BLOB" "$TESTTMP/held-blob"
  $ mononoke_repo verify --repo repo > "$TESTTMP/verify.out"
  [1]
  $ grep -E "^(FAILED|PASSED)|fsnodes|rederive" "$TESTTMP/verify.out"
  FAILED derived: derived data is recorded but missing:
      fsnodes: read: FAILED for 1 of * bookmark commits, such as *: * (glob)
  `admin derived-data -R REPO derive --rederive -T TYPE -i COMMIT` writes the data of a commit again
  $ mononoke_admin derived-data -R repo derive --rederive -T fsnodes -B heads/trunk
  $ ls "$FSNODE_BLOB" | wc -l
  1

or the record itself, for a commit that is not on a bookmark
  $ OLD="$(mononoke_admin convert -R repo --from git --to bonsai "$(git -C "$GIT_REPO" rev-parse HEAD~1)")"
  $ RECORD="$TESTTMP/blobstore/blobs/blob-repo0000.derived_root_fsnode.$OLD"
  $ mv "$RECORD" "$TESTTMP/held-blob"
  $ mononoke_repo verify --repo repo > "$TESTTMP/verify.out"
  [1]
  $ grep -E "^(FAILED|PASSED)|fsnodes" "$TESTTMP/verify.out"
  FAILED derived: derived data is recorded but missing:
      fsnodes: history: not derived for 1 of 4 commits, such as * (glob)
  $ mononoke_admin derived-data -R repo derive -T fsnodes -i "$OLD"
  $ mononoke_repo verify --repo repo | grep -E "^(FAILED|PASSED)"
  PASSED verify
