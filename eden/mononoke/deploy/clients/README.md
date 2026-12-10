# Client setup

What a user of a deployment needs, with `sl.example.com`, `git.example.com`
and `lfs.example.com` standing for its three host names. The clients are
stock `git` and `sl`.

A token is a password. Keep it out of files other users can read, out of
URLs and out of command lines, where it ends up in shell history and logs.

## A certificate from a private CA

Where the servers' certificate comes from the deployment's own certificate
authority, its operator hands out the CA's certificate, `ca.crt`. Tell each
client where it is, once; without that the client refuses the servers.

```sh
# git, and git-lfs, which reads git's setting
git config --global http.https://git.example.com/.sslCAInfo /path/to/ca.crt
git config --global http.https://lfs.example.com/.sslCAInfo /path/to/ca.crt
```

For `sl`, uncomment `[web]` and `cacerts` in `saplingrc`.

## git

The token is the password; the user name can be anything. Let git keep it
in the system's credential store, and it asks once:

```sh
# osxkeychain on macOS, manager with Git Credential Manager, libsecret on a Linux desktop
git config --global credential.https://git.example.com.helper osxkeychain
git clone https://git.example.com/repos/git/ro/REPO.git
```

Where there is no such store, the `cache` helper keeps it in memory for a
while. Do not use the `store` helper or `http.extraHeader`, which leave the
token in a plain file, and do not put it in the URL.

For automation, hand git the token in the environment:

```sh
git config --global credential.https://git.example.com.helper \
    '!f() { test "$1" = get && echo username=token && echo "password=$MONONOKE_TOKEN"; }; f'
```

### Seeing a push at once

A deployment as the chart sets it up lists a push the moment it returns:
there is nothing to do. This section is for a deployment whose operator
has turned on the servers' own copy of the refs
(`common.bookmarkCacheWarming` in the chart). Each replica then refreshes
its copy every 5 seconds, and a fetch or `ls-remote` straight after a push
may not show the push yet. Automation that pushes and then reads can ask
for more, with a request header:

```sh
# The push returns once the replica that took it lists the new ref.
git -c http.extraHeader='x-git-read-after-write-consistency: 1' push origin HEAD:main
# This listing reads the refs from the database, whichever replica answers.
git -c http.extraHeader='x-git-bypass-bookmark-cache: 1' ls-remote origin
```

With more than one replica only the second is a guarantee.

## git-lfs

Set the same helper for `https://lfs.example.com`, and point each clone at
the LFS server (in `.lfsconfig`, to share the setting through the repo):

```sh
git config lfs.url https://lfs.example.com/REPO
```

Write a `/` in the repo name as `%2F`.

## sl

`sl` works with repos that keep Sapling commit identities. A repo that
keeps Git identities is for `git` clients; `sl` reaches it only as a Git
remote (`sl clone --git https://git.example.com/repos/git/ro/REPO.git`).

Fill in `saplingrc` from this directory and follow the comment at its top.
Then:

```sh
sl clone --configfile /path/to/saplingrc mononoke://sl.example.com/REPO
```

Push with `sl push --to main`; the first push to an empty repo needs
`--create`. The file works with the released `sl` 0.2.20261103 as it is:
that release needs the server's URL and an `[auth]` group spelt out, and
both are in the file.

On a deployment with the servers' own copy of the refs (above), a clone
or pull made within a few seconds of a push may not see the push yet.

Limits of the client, not of the deployment:

- Releases without `experimental.edenapi-push-merges` (0.2.20261103 is one)
  cannot push a merge commit to a server with token login. Rebase instead.
- Sapling's LFS client cannot send the token: do not turn LFS on for repos
  that `sl` users work in.
- `sl` stops with `abort: fetching username` when the user it runs as has no
  entry in the user database, as in a container started with an arbitrary
  user id. Give that id an entry in `/etc/passwd`.

If the servers' certificate comes from a private CA, `git` needs
`http.sslCAInfo` set to the CA bundle, and `sl` the `[web]` section that
`saplingrc` has commented out.
