# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ . "${TEST_FIXTURES}/library-snapshot.sh"

Keep every blob, ephemeral ones included, in the object store blobstore, here
in its local directory form:

  $ DEFAULT_REPOTYPE=object_store base_snapshot_repo_setup client1 client2
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  $ grep -c 'object_store = { url = "file://' "$TESTTMP/mononoke-config/common/storage.toml"
  3

Each blob is one object named after its key:

  $ ls "$TESTTMP/blobstore"
  blobs
  staging
  $ ls "$TESTTMP/blobstore/blobs" | grep -c '^repo0000\.changeset\.blake2\.'
  1

Push a commit from one clone and read it back in the other:

  $ cd "$TESTTMP/client1"
  $ echo content > file
  $ hg add file
  $ hg commit -m "add file"
  $ hg push -q -r . --to master_bookmark --create
  $ cd "$TESTTMP/client2"
  $ hg pull -q -B master_bookmark
  $ hg log -r master_bookmark -T '{desc}\n'
  add file
  $ ls "$TESTTMP/blobstore/blobs" | grep -c '^repo0000\.changeset\.blake2\.'
  2

A snapshot goes through the ephemeral blobstore:

  $ cd "$TESTTMP/client1"
  $ echo untracked > untracked
  $ hg snapshot create
  snapshot: Snapshot created with id * (glob)
  0 files modified, 0 files added, 0 files removed, 0 files missing, 1 files untracked
  $ ls "$TESTTMP/blobstore/blobs" | grep -c '^eph1\.repo0000\.changeset\.blake2\.'
  1
  $ mononoke_admin ephemeral-store -R repo info -b 1
  BubbleID: 1
  ChangesetIDs: * (glob)
  RepoID: 0
  ExpiryDate: *+00:00 (glob)
  Status: Active
  BlobstorePrefix: eph1.

Nothing is left behind in the staging directory:

  $ ls "$TESTTMP/blobstore/staging"
