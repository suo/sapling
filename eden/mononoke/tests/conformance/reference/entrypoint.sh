#!/bin/sh
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# Configure and run the reference server.
#   /tls    server.crt and server.key
#   /users  one "name:token:group[,group]" per line; groups: readers, writers
#   /srv    repositories and LFS data, shared by all instances
#   REF_FAULTS      comma-separated deliberate misconfigurations (see README)
#   REF_LFS_ORIGIN  public origin of the LFS endpoint; set on one instance only
set -eu

faults=",${REF_FAULTS:-},"
has_fault() { case "$faults" in *,"$1",*) return 0 ;; *) return 1 ;; esac; }
printf '%s\n' "${REF_FAULTS:-}" > /etc/ref-faults

htpasswd=/etc/apache2/ref.htpasswd
htgroup=/etc/apache2/ref.htgroup
: > "$htpasswd"
readers= writers=
while IFS=: read -r name token groups; do
    [ -n "$name" ] || continue
    printf '%s' "$token" | htpasswd -i -B "$htpasswd" "$name" 2>/dev/null
    case ",$groups," in *,readers,*) readers="$readers $name" ;; esac
    case ",$groups," in *,writers,*) writers="$writers $name" ;; esac
done < /users
printf 'readers:%s\nwriters:%s\n' "$readers" "$writers" > "$htgroup"
chown root:www-data "$htpasswd" "$htgroup" && chmod 0640 "$htpasswd" "$htgroup"

mkdir -p /srv/git /srv/lfs
chown www-data:www-data /srv/git /srv/lfs

# Who may do what. Pushes are the receive-pack service.
push='%{QUERY_STRING} =~ /service=git-receive-pack/ || %{REQUEST_URI} =~ m#/git-receive-pack$#'
read_rule='Require group readers writers'
write_rule='Require group writers'
provider='AuthBasicProvider file'
has_fault authz-open-read && read_rule='Require valid-user'
has_fault authz-reader-can-push && write_rule="$read_rule"
if has_fault auth-accept-any; then
    provider='AuthBasicProvider anon
    Anonymous "*"
    Anonymous_MustGiveEmail off
    Anonymous_NoUserID off
    Anonymous_VerifyEmail off'
    read_rule='Require valid-user'
    write_rule='Require valid-user'
fi
trusted=
has_fault trust-identity-header && trusted='Require env REF_TRUSTED_USER'
# HTTP/2 is offered by the module's own configuration.
has_fault no-h2 && rm -f /etc/apache2/mods-enabled/http2.load /etc/apache2/mods-enabled/http2.conf

auth_block() {
    # $1: expression that is true for write requests
    cat <<CONF
    AuthType Basic
    AuthName "conformance reference"
    $provider
    AuthUserFile $htpasswd
    AuthGroupFile $htgroup
    AuthzSendForbiddenOnFailure On
    <RequireAny>
      $trusted
      <RequireAll>
        $read_rule
        <RequireAny>
          Require expr "!($1)"
          $write_rule
        </RequireAny>
      </RequireAll>
    </RequireAny>
CONF
}

git_service() {
    cat <<CONF
  SetEnv GIT_PROJECT_ROOT /srv/git
  SetEnv GIT_HTTP_EXPORT_ALL 1
  ScriptAlias /git/ /usr/local/libexec/git-core/git-http-backend/
CONF
}

{
    cat <<CONF
ServerName localhost
Listen 8443
Listen 8444
Listen 8080
LimitRequestBody 0
Timeout 600
SetEnvIf X-Forwarded-User "^(.+)\$" REF_TRUSTED_USER=\$1

<VirtualHost *:8443>
  SSLEngine on
  SSLCertificateFile /tls/server.crt
  SSLCertificateKeyFile /tls/server.key
$(git_service)
  <Location /git/>
$(auth_block "$push")
  </Location>
</VirtualHost>

<VirtualHost *:8444>
  SSLEngine on
  SSLCertificateFile /tls/server.crt
  SSLCertificateKeyFile /tls/server.key
  ProxyPass / http://127.0.0.1:9999/
  ProxyPassReverse / http://127.0.0.1:9999/
  <Location />
$(auth_block "%{REQUEST_METHOD} == 'PUT'")
  </Location>
</VirtualHost>

<VirtualHost *:8080>
CONF
    if has_fault plain-http; then
        git_service
        printf '  <Location /git/>\n%s\n  </Location>\n' "$(auth_block "$push")"
    else
        # HTTPS is required: refuse everything on the plain port.
        printf '  <Location />\n    Require all denied\n  </Location>\n'
    fi
    echo '</VirtualHost>'
} > /etc/apache2/sites-enabled/reference.conf

if [ -n "${REF_LFS_ORIGIN:-}" ]; then
    LFS_LISTEN=tcp://127.0.0.1:9999 LFS_EXTORIGIN="$REF_LFS_ORIGIN" LFS_PUBLIC=true \
    LFS_METADB=/srv/lfs/lfs.db LFS_CONTENTPATH=/srv/lfs/content \
        runuser -u www-data -- lfs-test-server > /var/log/lfs-test-server.log 2>&1 &
fi

set +u
. /etc/apache2/envvars
# A killed instance leaves its pid file and CGI socket behind.
rm -rf "$APACHE_RUN_DIR"
mkdir -p "$APACHE_RUN_DIR/socks" "$APACHE_LOCK_DIR" "$APACHE_LOG_DIR"
chown www-data "$APACHE_RUN_DIR/socks" "$APACHE_LOCK_DIR"
exec apache2 -D FOREGROUND
