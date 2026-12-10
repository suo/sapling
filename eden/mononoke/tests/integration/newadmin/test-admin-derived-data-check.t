# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ setup_common_config blob_files
  $ testtool_drawdag -R repo << EOF
  > A-B-C
  > # bookmark: C main
  > # bookmark: C also_main
  > # bookmark: A old
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2

Nothing is derived for the commits of the bookmarks
  $ mononoke_admin derived-data-check -R repo > "$TESTTMP/check.out"
  Error: repo lacks * of * derived data types for some bookmark (glob)
  [1]
  $ grep -E "^(fsnodes|unodes):" "$TESTTMP/check.out"
  fsnodes: not derived for 2 of 2 bookmark commits
  unodes: not derived for 2 of 2 bookmark commits

A type derived for one bookmark is still lacking for the other
  $ mononoke_admin derived-data -R repo derive -T unodes -B old
  $ mononoke_admin derived-data-check -R repo 2> /dev/null | grep -E "^(fsnodes|unodes):"
  fsnodes: not derived for 2 of 2 bookmark commits
  unodes: not derived for 1 of 2 bookmark commits

The check passes once every enabled type is derived for every bookmark
  $ mononoke_admin derived-data -R repo derive --all-types --all-bookmarks
  $ mononoke_admin derived-data-check -R repo > "$TESTTMP/check.out"
  $ grep -E "^(fsnodes|unodes):" "$TESTTMP/check.out"
  fsnodes: derived
  unodes: derived
  $ grep -cv ": derived$" "$TESTTMP/check.out"
  0
  [1]
