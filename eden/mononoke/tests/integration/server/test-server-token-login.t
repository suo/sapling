# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

# alice may read, writers may write
  $ cat > "$ACL_FILE" << ACLS
  > {
  >   "repos": {
  >     "default": {
  >       "actions": {
  >         "read": ["USER:alice", "GROUP:writers"],
  >         "draft": ["GROUP:writers"],
  >         "write": ["GROUP:writers"]
  >       }
  >     }
  >   }
  > }
  > ACLS
  $ setup_common_config
  $ cd "$TESTTMP"
  $ testtool_drawdag --print-hg-hashes -R repo --derive-all --no-default-files <<EOF
  > A-B
  > # modify: A "a" "a\n"
  > # modify: B "b" "b\n"
  > # bookmark: B master_bookmark
  > # message: A "a"
  > # message: B "b"
  > EOF
  A=9c7bec57ce44e5380b77562bf4bf9f41df23585d
  B=4bbe7bd603b4908c5e5bc14bc8b37061ef7c7c4e

  $ token_entry() {
  >   echo "{\"sha256\": \"$(printf %s "$1" | sha256sum | cut -d' ' -f1)\", \"identities\": [$2]}"
  > }
  $ echo "{\"tokens\": [$(token_entry alice-token '"USER:alice"'), $(token_entry bob-token '"USER:bob", "GROUP:writers"')]}" > "$TESTTMP/tokens.json"

# Start the server with TLS, without client certificates, with token login
  $ start_and_wait_for_mononoke_server --disable-mtls --auth-token-file "$TESTTMP/tokens.json"

# The client has no certificate either. It stays off the wire protocol, which
# a server with token login refuses.
  $ cat >> "$HGRCPATH" <<EOF
  > [auth]
  > mononoke.cert=
  > mononoke.key=
  > [experimental]
  > mononokepeer-lazy-connect=true
  > [push]
  > edenapi=true
  > EOF
  $ as_token() {
  >   hg --config "edenapi.headers={\"Authorization\": \"Bearer $1\"}" "${@:2}"
  > }

# Without a valid token nothing is served
  $ refusal() {
  >   "$@" 2>&1 | grep -o "server responded .*"
  > }
  $ refusal hg clone -q mono:repo anonymous
  server responded 401 Unauthorized for https://localhost:$LOCAL_PORT/edenapi/repo/bookmarks2: Authentication failed: credentials required
  $ refusal as_token wrong-token clone -q mono:repo wrong
  server responded 401 Unauthorized for https://localhost:$LOCAL_PORT/edenapi/repo/bookmarks2: Authentication failed: invalid or expired token

# Clone and file fetches carry the token
  $ as_token alice-token clone -q mono:repo alice
  $ cd alice
  $ hg log -r . -T '{node}\n'
  4bbe7bd603b4908c5e5bc14bc8b37061ef7c7c4e
  $ cat a b
  a
  b

# Push carries it: a reader may not push, a writer may
  $ echo c > c
  $ hg commit -qAm c
  $ as_token alice-token push -q -r . --to master_bookmark
  abort: permission denied: Repo write access for LandStack(Publishing) in repo 'repo' is not permitted with Identity for [USER:alice]
  (check that you have access to this repository)
  [255]
  $ as_token bob-token push -q -r . --to master_bookmark
  $ as_token bob-token push -q -r . --to other_bookmark --create

# Pull carries it
  $ cd "$TESTTMP"
  $ as_token alice-token clone -q mono:repo alice2 -u "$A"
  $ cd alice2
  $ refusal hg pull -q -B other_bookmark
  server responded 401 Unauthorized for https://localhost:$LOCAL_PORT/edenapi/repo/bookmarks2: Authentication failed: credentials required
  $ as_token alice-token pull -q -B other_bookmark
  $ as_token alice-token log -r remote/other_bookmark -T '{desc}\n'
  c
  $ as_token alice-token bookmarks --remote
     remote/master_bookmark           19599c85a6f2ea3ba4b6e96a92c3fd69762390a2
     remote/other_bookmark            19599c85a6f2ea3ba4b6e96a92c3fd69762390a2
  $ as_token alice-token goto -q remote/other_bookmark
  $ cat c
  c

# Deleting a bookmark goes over SLAPI too
  $ as_token alice-token push -q --delete other_bookmark
  abort: permission denied: Repo write access for DeleteBookmark(Publishing) in repo 'repo' is not permitted with Identity for [USER:alice]
  (check that you have access to this repository)
  [255]
  $ as_token bob-token push -q --delete other_bookmark
  $ as_token alice-token bookmarks --remote
     remote/master_bookmark           19599c85a6f2ea3ba4b6e96a92c3fd69762390a2

# The token can live in one private file: clone is given the file, and makes
# the new repo's config include it
  $ cd "$TESTTMP"
  $ cat > "$TESTTMP/token.rc" <<EOF
  > [edenapi]
  > headers = {"Authorization": "Bearer alice-token"}
  > EOF
  $ chmod 600 "$TESTTMP/token.rc"
  $ hg clone -q --configfile "$TESTTMP/token.rc" mono:repo included
  $ cd included
  $ grep "%include" .hg/hgrc
  %include $TESTTMP/token.rc
  $ hg pull -q -B master_bookmark
  $ hg log -r remote/master_bookmark -T '{desc}\n'
  c

# The wire protocol is refused, whatever the credentials
  $ cd "$TESTTMP/alice"
  $ echo d > d
  $ hg commit -qAm d
  $ as_token bob-token --config "http.extra_headers_json={\"Authorization\": \"Bearer bob-token\"}" --config push.edenapi=false push -q -r . --to master_bookmark 2>&1 | grep .
  abort: unexpected server response: "403 Forbidden": The wire protocol is not available on this server, which uses token login. Use SLAPI instead: set experimental.mononokepeer-lazy-connect=true and push.edenapi=true in the Sapling config.
  !
