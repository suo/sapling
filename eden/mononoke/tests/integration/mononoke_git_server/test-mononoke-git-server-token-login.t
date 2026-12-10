# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"
  $ REPOTYPE="blob_files"

# Grant access to the identities of tokens rather than of client certificates
  $ write_acls() {
  >   cat > "$ACL_FILE" <<ACLS
  > {
  >   "repos": {
  >     "default": {
  >       "actions": {
  >         "read": [$1],
  >         "draft": ["GROUP:writers"],
  >         "write": ["GROUP:writers"]
  >       }
  >     }
  >   }
  > }
  > ACLS
  > }
  $ write_acls '"USER:alice", "GROUP:writers", "USER:ci:ci-job"'
  $ setup_common_config $REPOTYPE
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
  $ cd "$TESTTMP"
  $ git clone -q "$GIT_REPO_ORIGIN"
  $ cd $GIT_REPO
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/object_list

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ quiet gitimport "$GIT_REPO" --derive-hg --generate-bookmarks full-repo
  $ set_mononoke_as_source_of_truth_for_git

# Tokens: alice may read, bob is a writer, carol is on no ACL, and one of
# alice's tokens has expired. Only their SHA-256 goes in the file.
  $ token_entry() {
  >   echo "{\"sha256\": \"$(printf %s "$1" | sha256sum | cut -d' ' -f1)\", \"identities\": [$2]$3}"
  > }
  $ write_tokens() {
  >   local IFS=,
  >   echo "{\"tokens\": [$*]}" > "$TESTTMP/tokens.json"
  > }
  $ ALICE="$(token_entry alice-token '"USER:alice"')"
  $ BOB="$(token_entry bob-token '"USER:bob", "GROUP:writers"')"
  $ CAROL="$(token_entry carol-token '"USER:carol"')"
  $ EXPIRED="$(token_entry expired-token '"USER:alice"' ', "expires": "2001-01-01T00:00:00Z"')"
  $ write_tokens "$ALICE" "$BOB" "$CAROL" "$EXPIRED"

# An OpenID Connect issuer whose tokens are also accepted: its signing key, the
# JWKS the server reads, and a way to issue a token for an audience
  $ b64url() {
  >   base64 -w0 | tr '+/' '-_' | tr -d '='
  > }
  $ openssl genrsa -out "$TESTTMP/issuer.pem" 2048 2>/dev/null
  $ MODULUS="$(openssl rsa -in "$TESTTMP/issuer.pem" -noout -modulus | cut -d= -f2 | xxd -r -p | b64url)"
  $ echo "{\"keys\": [{\"kty\": \"RSA\", \"kid\": \"key1\", \"alg\": \"RS256\", \"n\": \"$MODULUS\", \"e\": \"AQAB\"}]}" > "$TESTTMP/jwks.json"
  $ cat > "$TESTTMP/oidc.json" <<EOF
  > {
  >   "issuers": [
  >     {
  >       "issuer": "https://issuer.example.com",
  >       "audiences": ["mononoke"],
  >       "jwks_file": "$TESTTMP/jwks.json",
  >       "identity_prefix": "ci:",
  >       "identities": [{"type": "USER", "claim": "sub"}, {"identity": "GROUP:ci"}]
  >     }
  >   ]
  > }
  > EOF
  $ issue_jwt() {
  >   local header payload
  >   header="$(printf '{"alg":"RS256","typ":"JWT","kid":"key1"}' | b64url)"
  >   payload="$(printf '{"iss":"https://issuer.example.com","aud":"%s","sub":"ci-job","exp":%s}' "$1" "$(($(date +%s) + 600))" | b64url)"
  >   echo "$header.$payload.$(printf '%s.%s' "$header" "$payload" | openssl dgst -sha256 -sign "$TESTTMP/issuer.pem" -binary | b64url)"
  > }

# Start the Git server with TLS, without client certificates, with token login
  $ mononoke_git_service --disable-mtls --auth-token-file "$TESTTMP/tokens.json" --auth-oidc-config "$TESTTMP/oidc.json" --auth-reload-grace-secs 15
  $ URL="https://localhost:$MONONOKE_GIT_SERVICE_PORT/repos/git/ro/$REPONAME.git"

# Stock git, with no client certificate. A credential helper supplies the
# token as the password, here from the environment, or http.extraHeader sends
# it as a Bearer token.
  $ git_anonymous() {
  >   GIT_TERMINAL_PROMPT=0 git -c http.sslCAInfo="$TEST_CERTDIR/root-ca.crt" -c credential.helper= -c push.negotiate=false "$@"
  > }
  $ git_with_token() {
  >   local token="$1"; shift
  >   MONONOKE_TOKEN="$token" git_anonymous -c "credential.https://localhost:$MONONOKE_GIT_SERVICE_PORT.helper="'!f() { test "$1" = get && echo username=token && echo "password=$MONONOKE_TOKEN"; }; f' "$@"
  > }
  $ git_with_bearer() {
  >   local token="$1"; shift
  >   git_anonymous -c http.extraHeader="Authorization: Bearer $token" "$@"
  > }
  $ curl_server() {
  >   curl -s --noproxy localhost --cacert "$TEST_CERTDIR/root-ca.crt" "$@"
  > }

# The health check needs no credentials
  $ curl_server "https://localhost:$MONONOKE_GIT_SERVICE_PORT/health_check"
  I_AM_ALIVE

# Anything else is challenged for Basic credentials
  $ curl_server -o /dev/null -D - "$URL/info/refs?service=git-upload-pack" | tr -d '\r' | grep -i "^HTTP\|^www-authenticate"
  HTTP/1.1 401 Unauthorized
  www-authenticate: Basic realm="Mononoke", charset="UTF-8"
  $ git_anonymous clone -q "$URL" anonymous > "$TESTTMP/out" 2>&1
  [128]
  $ grep -c "could not read Username" "$TESTTMP/out"
  1

# A token from the credential helper clones the repo
  $ quiet git_with_token alice-token clone "$URL" alice
  $ cd alice
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/new_object_list
  $ diff -w $TESTTMP/new_object_list $TESTTMP/object_list
  $ cd "$TESTTMP"

# So does a Bearer token
  $ quiet git_with_bearer alice-token clone "$URL" alice-bearer
  $ git -C alice-bearer rev-parse HEAD | diff - <(git -C alice rev-parse HEAD)

# Unknown and expired tokens are refused
  $ git_with_token wrong-token clone -q "$URL" wrong
  remote: Authentication failed: invalid or expired token
  fatal: Authentication failed for 'https://localhost:*/repos/git/ro/repo.git/' (glob)
  [128]
  $ git_with_token expired-token clone -q "$URL" expired
  remote: Authentication failed: invalid or expired token
  fatal: Authentication failed for 'https://localhost:*/repos/git/ro/repo.git/' (glob)
  [128]
  $ curl_server -o /dev/null -D - -H "Authorization: Bearer wrong-token" "$URL/info/refs?service=git-upload-pack" | tr -d '\r' | grep -i "^HTTP\|^www-authenticate"
  HTTP/1.1 401 Unauthorized
  www-authenticate: Basic realm="Mononoke", charset="UTF-8"
  www-authenticate: Bearer realm="Mononoke", error="invalid_token"

# A token is the password, never the user name
  $ curl_server -o /dev/null -w '%{http_code}\n' -u git:alice-token "$URL/info/refs?service=git-upload-pack"
  200
  $ curl_server -o /dev/null -w '%{http_code}\n' -u alice-token: "$URL/info/refs?service=git-upload-pack"
  401

# A valid token whose identities are on no ACL is authenticated but not authorized
  $ git_with_token carol-token clone -q "$URL" carol > "$TESTTMP/out" 2>&1
  [128]
  $ grep -c "error: 403" "$TESTTMP/out"
  1
  $ grep -o "identities \[USER:carol\]" "$TESTTMP/out"
  identities [USER:carol]

# An ID token from the issuer logs in as the identities its claims map to (the
# ACL names USER:ci:ci-job), as a Bearer token and as a password
  $ JWT="$(issue_jwt mononoke)"
  $ git_with_bearer "$JWT" ls-remote "$URL" refs/heads/master_bookmark | wc -l
  1
  $ git_with_token "$JWT" ls-remote "$URL" refs/heads/master_bookmark | wc -l
  1
  $ git_with_token "$(issue_jwt another-service)" ls-remote "$URL"
  remote: Authentication failed: invalid or expired token
  fatal: Authentication failed for 'https://localhost:*/repos/git/ro/repo.git/' (glob)
  [128]
  $ git_with_token "${JWT%?}x" ls-remote "$URL"
  remote: Authentication failed: invalid or expired token
  fatal: Authentication failed for 'https://localhost:*/repos/git/ro/repo.git/' (glob)
  [128]

# git asks for other credentials when the server refuses a configured header
  $ git_with_bearer wrong-token ls-remote "$URL"
  fatal: could not read Username for 'https://localhost:$LOCAL_PORT': terminal prompts disabled
  [128]

# A writer can push; a reader cannot
  $ cd alice
  $ echo "pushed by bob" > pushed
  $ git add pushed
  $ git commit -qm "Add pushed"
  $ git_with_token alice-token push -q origin HEAD:master_bookmark > "$TESTTMP/out" 2>&1
  [1]
  $ quiet git_with_token bob-token push origin HEAD:master_bookmark
  $ remote_head() {
  >   git_with_token "$1" ls-remote "$URL" refs/heads/master_bookmark | cut -f1
  > }
  $ for _ in $(seq 30); do
  >   [ "$(remote_head alice-token)" = "$(git rev-parse HEAD)" ] && break
  >   sleep 1
  > done
  $ remote_head alice-token | diff - <(git rev-parse HEAD)
  $ cd "$TESTTMP"

# Removing a token from the file revokes it without a restart
  $ write_tokens "$BOB" "$CAROL"
  $ sleep 2
  $ git_with_token alice-token ls-remote "$URL"
  remote: Authentication failed: invalid or expired token
  fatal: Authentication failed for 'https://localhost:*/repos/git/ro/repo.git/' (glob)
  [128]
  $ remote_head bob-token | wc -l
  1

# Editing the ACL file grants access without a restart
  $ write_acls '"USER:alice", "USER:carol", "GROUP:writers"'
  $ for _ in $(seq 30); do
  >   git_with_token carol-token ls-remote "$URL" > /dev/null 2>&1 && break
  >   sleep 1
  > done
  $ remote_head carol-token | wc -l
  1

# A token file that stops loading leaves its tokens in force for the grace
# period, which starts when the server first finds it broken. After that no
# token is accepted and the health check fails, until the file loads again.
  $ health() {
  >   curl_server -o /dev/null -w '%{http_code}\n' "https://localhost:$MONONOKE_GIT_SERVICE_PORT/health_check"
  > }
  $ echo '{"tokens": [' > "$TESTTMP/tokens.json"
  $ sleep 2
  $ remote_head bob-token | wc -l
  1
  $ health
  200
  $ sleep 16
  $ curl_server -o /dev/null -w '%{http_code}\n' -u git:bob-token "$URL/info/refs?service=git-upload-pack"
  503
  $ health
  503
  $ write_tokens "$BOB"
  $ sleep 2
  $ health
  200
  $ remote_head bob-token | wc -l
  1
  $ git_with_token carol-token ls-remote "$URL"
  remote: Authentication failed: invalid or expired token
  fatal: Authentication failed for 'https://localhost:*/repos/git/ro/repo.git/' (glob)
  [128]
