# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ COMMIT_IDENTITY_SCHEME=3 setup_common_config blob_files

One repo for each combination of the flags that say what a second import may
do to the refs of a repo that is in use
  $ COMBINATIONS="plain keep delete nonff keep-nonff delete-nonff mirror keep-mirror delete-mirror nonff-mirror keep-nonff-mirror delete-nonff-mirror"
  $ ID=1
  $ for NAME in $COMBINATIONS; do
  >   COMMIT_IDENTITY_SCHEME=3 REPOID=$ID REPONAME=$NAME setup_mononoke_repo_config "$NAME"
  >   ID=$((ID + 1))
  > done
  $ cd "$TESTTMP"

The repo lifecycle tool, with the config flags of this test and without the
time and memory it reports for each stage
  $ function mononoke_repo {
  >   render_mononoke_config
  >   GLOG_minloglevel=5 python3 "$TEST_FIXTURES/../../tools/repo_lifecycle/mononoke_repo.py" \
  >     "${CACHE_ARGS[@]}" "${COMMON_ARGS[@]}" --config-tier "$MONONOKE_CONFIG_TIER" "$@" 2>&1 \
  >     | sed -E 's/ ok in [0-9.]+s(, peak [0-9]+ MiB)?/ ok/' | grep -v '\] \.\.\.$'
  >   return "${PIPESTATUS[0]}"
  > }

A Git repository with a branch and an annotated tag, imported into every repo
  $ GIT_REPO="$TESTTMP/source"
  $ git init -q -b main "$GIT_REPO"
  $ cd "$GIT_REPO"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qm "Add file1"
  $ git tag -a -m "first release" v1
  $ cd "$TESTTMP"
  $ mononoke_admin bootstrap-repo --all-repos | grep -c "(created)"
  13
  $ for NAME in $COMBINATIONS; do
  >   mononoke_repo import-git --repo "$NAME" --source "$GIT_REPO" --work-dir "$TESTTMP/import-$NAME" --no-walk | tail -n 1
  > done | uniq -c | sed 's/^ *//'
  12 PASSED import-git
  $ mononoke_git_service
  $ CLONE_ARGS=(--git-config "http.sslCAInfo=$TEST_CERTDIR/root-ca.crt"
  >   --git-config "http.sslCert=$TEST_CERTDIR/client0.crt"
  >   --git-config "http.sslKey=$TEST_CERTDIR/client0.key")

The source moves on: a new commit and a new tag
  $ cd "$GIT_REPO"
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qm "Add file2"
  $ git tag -a -m "second release" v2
  $ cd "$TESTTMP"

A user of a repo pushes what the flags of its combination are for: a commit
to the branch of the source, which the import then has to take off that
branch (nonff), and a branch that the source does not have (keep, delete).
Then the source is imported again with those flags, compared with a bundle
of the repo and with a clone from the Git server. Shown are the stages that
tell what happened to the refs, what the report lists, the source of truth,
and where the Git server has the two branches afterwards
  $ function import_again {
  >   local name="$1" url="$MONONOKE_GIT_SERVICE_BASE_URL/$1.git"
  >   shift
  >   mononoke_repo import-git --repo "$name" --source "$GIT_REPO" --work-dir "$TESTTMP/import-$name" \
  >     --no-walk --clone-url "$url" "${CLONE_ARGS[@]}" "$@" > "$TESTTMP/$name.out"
  >   echo "exit code $? with ${*:-no flags}"
  >   grep -E "^\[(check|compare|clone|open)\]|^(PASSED|FAILED)|closed to" "$TESTTMP/$name.out" \
  >     | sed -E 's/^\[check\] ok: .*; refs: /[check] ok: refs: /'
  >   jq -c '.refs | {rewound: [.rewound[].ref], deleted: [.deleted[].ref], kept: [.kept[].ref]}' "$TESTTMP/import-$name/report.json"
  >   mononoke_admin git-source-of-truth -R "$name" show
  > }
  $ function served {
  >   local name="$1" ref="$2" expected="$3" commit
  >   commit="$(git_client ls-remote --quiet "$MONONOKE_GIT_SERVICE_BASE_URL/$name.git" "refs/heads/$ref" | cut -f1)"
  >   if [[ -n "$commit" && "$commit" == "$expected" ]]; then echo "$ref: $4"; else echo "$ref: ${commit:-gone}"; fi
  > }
  $ function scenario {
  >   local name="$1" flags=()
  >   quiet git_client clone "$MONONOKE_GIT_SERVICE_BASE_URL/$name.git" "$TESTTMP/user-$name"
  >   cd "$TESTTMP/user-$name"
  >   if [[ "$name" == *nonff* ]]; then
  >     echo "by a user" > user-file
  >     git add user-file
  >     git commit -qm "By a user"
  >     git_client push -q origin HEAD:refs/heads/main
  >     flags+=(--allow-non-fast-forward)
  >   fi
  >   if [[ "$name" == *keep* || "$name" == *delete* ]]; then
  >     git checkout -q -b only-here
  >     echo "only here" > only-here-file
  >     git add only-here-file
  >     git commit -qm "Only here"
  >     git_client push -q origin only-here
  >   fi
  >   [[ "$name" == *keep* ]] && flags+=(--keep-missing-refs)
  >   [[ "$name" == *delete* ]] && flags+=(--delete-missing-refs)
  >   [[ "$name" == *mirror* ]] && flags+=(--mirror)
  >   cd "$TESTTMP"
  >   import_again "$name" "${flags[@]}"
  >   served "$name" main "$(git -C "$GIT_REPO" rev-parse main)" "the source's"
  >   served "$name" only-here "$(git -C "$TESTTMP/user-$name" rev-parse -q --verify only-here)" "the user's"
  > }

Without flags the refs of the repo may only move forward
  $ scenario plain
  exit code 0 with no flags
  [check] ok: refs: 1 new, 1 moved forward, 0 not fast-forward, 0 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":[],"deleted":[],"kept":[]}
  plain (id 1): mononoke
  main: the source's
  only-here: gone

A branch that only the repo has is kept where it is, with its commit
  $ scenario keep
  exit code 0 with --keep-missing-refs
  [check] ok: refs: 1 new, 1 moved forward, 0 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 3 objects
  [clone] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 3 objects
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":[],"deleted":[],"kept":["refs/heads/only-here"]}
  keep (id 2): mononoke
  main: the source's
  only-here: the user's

or deleted
  $ scenario delete
  exit code 0 with --delete-missing-refs
  [check] ok: refs: 1 new, 1 moved forward, 0 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":[],"deleted":["refs/heads/only-here"],"kept":[]}
  delete (id 3): mononoke
  main: the source's
  only-here: gone

A commit that only the repo has is taken off the source's branch
  $ scenario nonff
  exit code 0 with --allow-non-fast-forward
  [check] ok: refs: 1 new, 0 moved forward, 1 not fast-forward, 0 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":["refs/heads/main"],"deleted":[],"kept":[]}
  nonff (id 4): mononoke
  main: the source's
  only-here: gone

The kept branch then still holds that commit
  $ scenario keep-nonff
  exit code 0 with --allow-non-fast-forward --keep-missing-refs
  [check] ok: refs: 1 new, 0 moved forward, 1 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 6 objects
  [clone] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 6 objects
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":["refs/heads/main"],"deleted":[],"kept":["refs/heads/only-here"]}
  keep-nonff (id 5): mononoke
  main: the source's
  only-here: the user's

  $ scenario delete-nonff
  exit code 0 with --allow-non-fast-forward --delete-missing-refs
  [check] ok: refs: 1 new, 0 moved forward, 1 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":["refs/heads/main"],"deleted":["refs/heads/only-here"],"kept":[]}
  delete-nonff (id 6): mononoke
  main: the source's
  only-here: gone

With --mirror the same happens to the refs, and the repo stays closed
  $ scenario mirror
  exit code 0 with --mirror
  [check] ok: refs: 1 new, 1 moved forward, 0 not fast-forward, 0 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  mirror is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R mirror set mononoke`
  PASSED import-git
  {"rewound":[],"deleted":[],"kept":[]}
  mirror (id 7): locked
  main: the source's
  only-here: gone

  $ scenario keep-mirror
  exit code 0 with --keep-missing-refs --mirror
  [check] ok: refs: 1 new, 1 moved forward, 0 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 3 objects
  [clone] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 3 objects
  keep-mirror is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R keep-mirror set mononoke`
  PASSED import-git
  {"rewound":[],"deleted":[],"kept":["refs/heads/only-here"]}
  keep-mirror (id 8): locked
  main: the source's
  only-here: the user's

  $ scenario delete-mirror
  exit code 0 with --delete-missing-refs --mirror
  [check] ok: refs: 1 new, 1 moved forward, 0 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  delete-mirror is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R delete-mirror set mononoke`
  PASSED import-git
  {"rewound":[],"deleted":["refs/heads/only-here"],"kept":[]}
  delete-mirror (id 9): locked
  main: the source's
  only-here: gone

  $ scenario nonff-mirror
  exit code 0 with --allow-non-fast-forward --mirror
  [check] ok: refs: 1 new, 0 moved forward, 1 not fast-forward, 0 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  nonff-mirror is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R nonff-mirror set mononoke`
  PASSED import-git
  {"rewound":["refs/heads/main"],"deleted":[],"kept":[]}
  nonff-mirror (id 10): locked
  main: the source's
  only-here: gone

  $ scenario keep-nonff-mirror
  exit code 0 with --allow-non-fast-forward --keep-missing-refs --mirror
  [check] ok: refs: 1 new, 0 moved forward, 1 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 6 objects
  [clone] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 6 objects
  keep-nonff-mirror is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R keep-nonff-mirror set mononoke`
  PASSED import-git
  {"rewound":["refs/heads/main"],"deleted":[],"kept":["refs/heads/only-here"]}
  keep-nonff-mirror (id 11): locked
  main: the source's
  only-here: the user's

  $ scenario delete-nonff-mirror
  exit code 0 with --allow-non-fast-forward --delete-missing-refs --mirror
  [check] ok: refs: 1 new, 0 moved forward, 1 not fast-forward, 1 missing from the source, 1 unchanged
  [compare] ok: 3 refs and 8 objects identical
  [clone] ok: 3 refs and 8 objects identical
  delete-nonff-mirror is closed to Git pushes (source of truth: locked); open it with `admin git-source-of-truth -R delete-nonff-mirror set mononoke`
  PASSED import-git
  {"rewound":["refs/heads/main"],"deleted":["refs/heads/only-here"],"kept":[]}
  delete-nonff-mirror (id 12): locked
  main: the source's
  only-here: gone

The report names the kept ref with the commit it is on
  $ jq -r '.refs.kept[] | "\(.ref) \(.commit)"' "$TESTTMP/import-keep/report.json" | diff - <(echo "refs/heads/only-here $(git -C "$TESTTMP/user-keep" rev-parse only-here)")

An import that keeps a ref can be run again
  $ import_again keep --keep-missing-refs
  exit code 0 with --keep-missing-refs
  [check] ok: refs: 0 new, 0 moved forward, 0 not fast-forward, 1 missing from the source, 3 unchanged
  [compare] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 3 objects
  [clone] ok: 3 refs and 8 objects identical; 1 kept refs unchanged, which alone reach 3 objects
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":[],"deleted":[],"kept":["refs/heads/only-here"]}
  keep (id 2): mononoke

Keeping and deleting contradict each other
  $ mononoke_repo import-git --repo keep --source "$GIT_REPO" --keep-missing-refs --delete-missing-refs > "$TESTTMP/both.out"
  [2]
  $ tail -n 1 "$TESTTMP/both.out"
  mononoke_repo.py [MONONOKE ARGS...] import-git: error: argument --delete-missing-refs: not allowed with argument --keep-missing-refs/--no-prune

A stage that fails after the import leaves a repo that accepted pushes open
when the run changed none of its refs. Here the clone cannot be made
  $ function failing_import {
  >   mononoke_repo import-git --repo "$1" --source "$GIT_REPO" --work-dir "$TESTTMP/import-$1" \
  >     --no-walk --clone-url "$TESTTMP/no-such-repo.git" "${@:2}" > "$TESTTMP/$1.out"
  >   echo "exit code $?"
  >   sed -n '/^FAILED/p; /^(log:/,$p' "$TESTTMP/$1.out" | grep -v "^(log:"
  >   mononoke_admin git-source-of-truth -R "$1" show
  > }
  $ failing_import keep --keep-missing-refs
  exit code 1
  FAILED clone: git exited with 128
  keep has the refs it had before this run, so it was opened again: it accepts pushes as before
  keep (id 2): mononoke

When the run did change refs, the repo stays locked, and the message names
them and the command that opens the repo
  $ cd "$GIT_REPO"
  $ echo "this is file3" > file3
  $ git add file3
  $ git commit -qm "Add file3"
  $ cd "$TESTTMP"
  $ failing_import plain
  exit code 1
  FAILED clone: git exited with 128
  This run changed 1 refs of plain before it failed:
      refs/heads/main: * -> * (glob)
  plain accepted pushes before this run and stays locked. Run the import again to finish it, or reopen the repo as it is with `admin git-source-of-truth -R plain set mononoke`
  plain (id 1): locked

Running the import again finishes it
  $ import_again plain
  exit code 0 with no flags
  [check] ok: refs: 0 new, 0 moved forward, 0 not fast-forward, 0 missing from the source, 3 unchanged
  [compare] ok: 3 refs and 11 objects identical
  [clone] ok: 3 refs and 11 objects identical
  [open] ok: source of truth: mononoke
  PASSED import-git
  {"rewound":[],"deleted":[],"kept":[]}
  plain (id 1): mononoke
