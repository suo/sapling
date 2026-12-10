# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ COMMIT_IDENTITY_SCHEME=3 setup_common_config blob_files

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

The repo was prepared the usual way, so it is empty and accepts pushes
  $ mononoke_admin bootstrap-repo -R repo
  repo (id 0): HEAD: refs/heads/main (created), source of truth: mononoke (created)

Import the repository as a mirror: the repo is locked while its refs are set,
gets the refs and the HEAD of the source, and stays closed to pushes
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" --mirror
  [fetch] ok: 2 commits, 4 refs (2 tags), HEAD refs/heads/trunk
  [check] ok: source of truth: mononoke, locked for the import, no paths that differ only by case
  repo does not interpret LFS pointers: pointer files are imported as plain files
  [import] ok
  [config] ok: git repo
  [derive] ok
  [derived] ok: * types derived for every bookmark (glob)
  [walk] ok: * nodes loaded (glob)
  [git-bundle] ok: bundle of * bytes unpacks and passes fsck (glob)
  [compare] ok: 4 refs and 7 objects identical
  repo is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R repo set mononoke`
  PASSED import-git
  $ mononoke_admin bookmarks -R repo list | cut -d' ' -f2
  heads/side
  heads/trunk
  tags/light
  tags/v1
  $ mononoke_admin git-symref -R repo get --symref-name HEAD
  The symbolic ref HEAD points to branch trunk

A clone from the Git server has the refs and objects of the source
  $ mononoke_git_service
  $ quiet git_client clone --mirror "$MONONOKE_GIT_SERVICE_BASE_URL/repo.git" "$TESTTMP/clone.git"
  $ mononoke_repo compare-git "$TESTTMP/import-repo/source.git" "$TESTTMP/clone.git"
  [compare] ok: 4 refs and 7 objects identical
  PASSED compare-git

The source moves on: a new commit, a new tag and a deleted branch. A second
import follows it, and opens the repo to pushes
  $ cd "$GIT_REPO"
  $ echo "this is file3" > file3
  $ git add file3
  $ git commit -qm "Add file3"
  $ git tag -a -m "second release" v2
  $ git branch -q -D side
  $ cd "$TESTTMP"
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO" | grep -E "fetch|compare|open|PASSED"
  [fetch] ok: 3 commits, 4 refs (3 tags), HEAD refs/heads/trunk
  [compare] ok: 4 refs and 11 objects identical
  [open] ok: source of truth: mononoke
  PASSED import-git
  $ mononoke_admin bookmarks -R repo list | cut -d' ' -f2
  heads/trunk
  tags/light
  tags/v1
  tags/v2

An import would replace the refs of a repo that accepts pushes, so it is
refused
  $ mononoke_repo import-git --repo repo --source "$GIT_REPO"
  [fetch] ok: 3 commits, 4 refs (3 tags), HEAD refs/heads/trunk
  FAILED check: repo accepts pushes (its source of truth is mononoke), and an import replaces its refs with the source's. Lock it with `admin git-source-of-truth -R repo set locked`, or pass --force
  [1]

The stored data is complete
  $ mononoke_repo verify --repo repo
  [config] ok: git repo
  [derive] ok
  [derived] ok: * types derived for every bookmark (glob)
  [walk] ok: * nodes loaded (glob)
  [git-bundle] ok: bundle of * bytes unpacks and passes fsck (glob)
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

and once a commit's Git object is gone, which only the bundle reads
  $ COMMIT_BLOB="$TESTTMP/blobstore/blobs/blob-repo0000.git_object.$(git -C "$GIT_REPO" rev-parse HEAD)"
  $ mv "$COMMIT_BLOB" "$TESTTMP/held-blob"
  $ mononoke_repo verify --repo repo > "$TESTTMP/verify.out"
  [1]
  $ grep -E "^(FAILED|PASSED)" "$TESTTMP/verify.out"
  FAILED git-bundle: admin exited with 1
  $ mv "$TESTTMP/held-blob" "$COMMIT_BLOB"
  $ mononoke_repo verify --repo repo | grep -E "^(FAILED|PASSED)"
  PASSED verify
