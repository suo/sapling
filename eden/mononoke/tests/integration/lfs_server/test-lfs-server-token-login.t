# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

# alice may read and write, dave may only read, carol is on no ACL
  $ cat > "$ACL_FILE" << ACLS
  > {
  >   "repos": {
  >     "default": {
  >       "actions": {
  >         "read": ["USER:alice", "USER:dave"],
  >         "draft": ["USER:alice"],
  >         "write": ["USER:alice"]
  >       }
  >     }
  >   }
  > }
  > ACLS
  $ setup_common_config

# Enforce the draft ACL
  $ merge_just_knobs <<EOF
  > {
  >   "bools": {
  >     "scm/mononoke:mononoke_enforce_draft_acl": true
  >   }
  > }
  > EOF

  $ token_entry() {
  >   echo "{\"sha256\": \"$(printf %s "$1" | sha256sum | cut -d' ' -f1)\", \"identities\": [\"$2\"]}"
  > }
  $ echo "{\"tokens\": [$(token_entry alice-token USER:alice), $(token_entry dave-token USER:dave), $(token_entry carol-token USER:carol)]}" > "$TESTTMP/tokens.json"

# Start an LFS server with TLS, without client certificates, with token login.
# Nothing turns on ACL enforcement: token login implies it.
  $ LFS_ROOT="$(lfs_server --tls --disable-mtls --dont-require-client-info --auth-token-file "$TESTTMP/tokens.json")"
  $ LFS_URI="$LFS_ROOT/repo"
  $ curl_server() {
  >   curl -s --noproxy localhost --cacert "$TEST_CERTDIR/root-ca.crt" "$@"
  > }
  $ batch() {
  >   curl_server -X POST -H "Content-Type: application/vnd.git-lfs+json" -d "$1" "${@:2}" "$LFS_URI/objects/batch"
  > }
  $ status() {
  >   tr -d '\r' | grep -i "^HTTP\|^www-authenticate"
  > }

# The health check needs no credentials
  $ curl_server "$LFS_ROOT/health_check"
  I_AM_ALIVE (no-eol)

# The API does: no credentials are challenged, bad ones refused
  $ batch '{"operation": "download", "objects": []}' -o /dev/null -D - | status
  HTTP/1.1 401 Unauthorized
  www-authenticate: Basic realm="Mononoke", charset="UTF-8"
  $ batch '{"operation": "download", "objects": []}' -o /dev/null -D - -u git:wrong-token | status
  HTTP/1.1 401 Unauthorized
  www-authenticate: Basic realm="Mononoke", charset="UTF-8"
  $ curl_server -o /dev/null -D - "$LFS_ROOT/config" | status
  HTTP/1.1 401 Unauthorized
  www-authenticate: Basic realm="Mononoke", charset="UTF-8"

# A token is accepted as a Basic password and as a Bearer token
  $ batch '{"operation": "download", "objects": []}' -u git:alice-token
  {"transfer":"basic","objects":[]} (no-eol)
  $ batch '{"operation": "download", "objects": []}' -H "Authorization: Bearer alice-token"
  {"transfer":"basic","objects":[]} (no-eol)

# A valid token that is on no ACL is refused: ACLs are enforced
  $ batch '{"operation": "download", "objects": []}' -o /dev/null -D - -u git:carol-token | status
  HTTP/1.1 403 Forbidden

# Stock git-lfs: git's credential helper supplies the token, for the batch API
# and for the upload and download links the batch API returns
  $ git init -q --bare "$TESTTMP/origin.git"
  $ setup_lfs_client() {
  >   quiet git lfs install --local
  >   git config lfs.url "$LFS_URI"
  >   git config http.sslCAInfo "$TEST_CERTDIR/root-ca.crt"
  >   echo "https://git:$1@${LFS_ROOT#https://}" > "$TESTTMP/credentials-$1"
  >   git config credential.helper "store --file=$TESTTMP/credentials-$1"
  > }
  $ export GIT_TERMINAL_PROMPT=0
  $ git init -q "$TESTTMP/work"
  $ cd "$TESTTMP/work"
  $ setup_lfs_client alice-token
  $ git remote add origin "$TESTTMP/origin.git"
  $ quiet git lfs track "*.bin"
  $ echo "contents of a large file" > large.bin
  $ git add .gitattributes large.bin
  $ git commit -qm "Add an LFS file"
  $ quiet git push origin HEAD:refs/heads/main
  $ OID="$(sha256sum < large.bin | cut -d' ' -f1)"

# The object is on the server, behind the token
  $ curl_server -o /dev/null -D - "$LFS_URI/download_sha256/$OID" | status
  HTTP/1.1 401 Unauthorized
  www-authenticate: Basic realm="Mononoke", charset="UTF-8"
  $ curl_server -u git:alice-token "$LFS_URI/download_sha256/$OID"
  contents of a large file

# A reader can download but not upload
  $ curl_server -u git:dave-token "$LFS_URI/download_sha256/$OID"
  contents of a large file
  $ HELLO_OID="$(printf hello | sha256sum | cut -d' ' -f1)"
  $ curl_server -X PUT --data-binary hello -o /dev/null -D - -u git:dave-token "$LFS_URI/upload/$HELLO_OID/5" | status
  HTTP/1.1 403 Forbidden
  $ curl_server -X PUT --data-binary hello -o /dev/null -D - -u git:alice-token "$LFS_URI/upload/$HELLO_OID/5" | status
  HTTP/1.1 200 OK

# Token login is the same over plain HTTP, as served behind a load balancer
# that terminates TLS
  $ LFS_HTTP_URI="$(lfs_server --dont-require-client-info --auth-token-file "$TESTTMP/tokens.json")/repo"
  $ curl -s --noproxy '*' -o /dev/null -D - "$LFS_HTTP_URI/download_sha256/$OID" | status
  HTTP/1.1 401 Unauthorized
  www-authenticate: Basic realm="Mononoke", charset="UTF-8"
  $ curl -s --noproxy '*' -u git:alice-token "$LFS_HTTP_URI/download_sha256/$OID"
  contents of a large file

# An address that keeps failing to log in is turned away for a while, whatever
# it sends next
  $ LIMITED_URI="$(lfs_server --dont-require-client-info --auth-token-file "$TESTTMP/tokens.json" --auth-failed-login-limit 3)/repo"
  $ for token in wrong-1 wrong-2 wrong-3 alice-token; do
  >   curl -s --noproxy '*' -o /dev/null -D - -u "git:$token" "$LIMITED_URI/download_sha256/$OID" | tr -d '\r' | grep -i "^HTTP\|^retry-after" | sed 's/after: [0-9]*/after: N/'
  > done
  HTTP/1.1 401 Unauthorized
  HTTP/1.1 401 Unauthorized
  HTTP/1.1 401 Unauthorized
  HTTP/1.1 429 Too Many Requests
  retry-after: N
  $ curl -s --noproxy '*' -o /dev/null -w '%{http_code}\n' "$LIMITED_URI/download_sha256/$OID"
  401

# A fresh clone downloads it with the token
  $ cd "$TESTTMP"
  $ GIT_LFS_SKIP_SMUDGE=1 git clone -q --branch main "$TESTTMP/origin.git" clone
  $ cd clone
  $ setup_lfs_client alice-token
  $ quiet git lfs pull
  $ cat large.bin
  contents of a large file

# Without a valid token git-lfs cannot fetch it
  $ cd "$TESTTMP"
  $ GIT_LFS_SKIP_SMUDGE=1 git clone -q --branch main "$TESTTMP/origin.git" clone-wrong
  $ cd clone-wrong
  $ setup_lfs_client wrong-token
  $ git lfs pull > "$TESTTMP/out" 2>&1
  [2]
  $ head -1 large.bin
  version https://git-lfs.github.com/spec/v1
