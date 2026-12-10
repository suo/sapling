# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

Keep every blob, ephemeral ones included, in the object store blobstore, here
in its local directory form. Expired snapshots are deleted, since the store
cannot expire blobs by itself:

  $ INFINITEPUSH_ALLOW_WRITES=true BUBBLE_DELETION_MODE=2 setup_common_config blob_files
  $ sed -i 's|blob_files = { path = "\([^"]*\)" }|object_store = { url = "file://\1" }|' "$TESTTMP/mononoke-config/common/storage.toml"
  $ grep -c 'object_store = { url = "file://' "$TESTTMP/mononoke-config/common/storage.toml"
  3
  $ cd "$TESTTMP"
  $ cat >> "$HGRCPATH" <<EOF
  > [extensions]
  > snapshot =
  > commitcloud =
  > amend =
  > EOF
  $ testtool_drawdag -R repo --print-hg-hashes << EOF
  > A
  > EOF
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  $ mononoke
  $ wait_for_mononoke
  $ for clone in client1 client2; do hg clone -q mono:repo "$clone"; hg -R "$clone" checkout -q "$A"; done

Each blob is one object named after its key:

  $ ls "$TESTTMP/blobstore/objects" | grep -c '^repo0000\.changeset\.blake2\.'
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
  $ ls "$TESTTMP/blobstore/objects" | grep -c '^repo0000\.changeset\.blake2\.'
  2

A snapshot goes through the ephemeral blobstore:

  $ cd "$TESTTMP/client1"
  $ echo untracked > untracked
  $ hg snapshot create
  snapshot: Snapshot created with id * (glob)
  0 files modified, 0 files added, 0 files removed, 0 files missing, 1 files untracked
  $ ls "$TESTTMP/blobstore/objects" | grep -c '^eph1\.repo0000\.changeset\.blake2\.'
  1
  $ mononoke_admin ephemeral-store -R repo info -b 1
  BubbleID: 1
  ChangesetIDs: * (glob)
  RepoID: 0
  ExpiryDate: *+00:00 (glob)
  Status: Active
  BlobstorePrefix: eph1.

The store cannot expire blobs by itself, so deleting the snapshot removes them:

  $ mononoke_admin ephemeral-store -R repo delete -b 1
  Bubble 1 contains changesets: [*] (glob)
  Cleaned up bubble 1 and deleted * blob keys contained in it (glob)
  Deleted 1 of 1 bubbles in *, 0 of them had blob keys that were already deleted, 0 failed (glob)
  $ ls "$TESTTMP/blobstore/objects" | grep -c '^eph1\.'
  0
  [1]

Nothing is left behind in the staging directory, nor by the checks made when
the stores were opened:

  $ ls "$TESTTMP/blobstore/staging"
  $ ls "$TESTTMP/blobstore/objects" | grep -c '^%'
  0
  [1]
