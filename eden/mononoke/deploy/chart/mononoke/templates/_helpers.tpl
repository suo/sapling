{{/* Names and labels. */}}
{{- define "mononoke.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 40 | trimSuffix "-" }}
{{- end }}

{{- define "mononoke.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 40 | trimSuffix "-" }}
{{- else if contains (include "mononoke.name" .) .Release.Name }}
{{- .Release.Name | trunc 40 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name (include "mononoke.name" .) | trunc 40 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "mononoke.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | quote }}
app.kubernetes.io/name: {{ include "mononoke.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/* Selector labels of one component: (dict "root" $ "component" "git-server"). */}}
{{- define "mononoke.selectorLabels" -}}
app.kubernetes.io/name: {{ include "mononoke.name" .root }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/component: {{ .component }}
{{- end }}

{{- define "mononoke.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "mononoke.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{- define "mononoke.image" -}}
{{- if .Values.image.digest }}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest }}
{{- else }}
{{- printf "%s:%s" .Values.image.repository (required "image.tag or image.digest is required: the chart does not guess which image to run" .Values.image.tag) }}
{{- end }}
{{- end }}

{{/* The image with the migration, config and admin tools. */}}
{{- define "mononoke.toolsImage" -}}
{{- $tools := .Values.toolsImage -}}
{{- if not $tools.repository }}
{{- include "mononoke.image" . }}
{{- else if $tools.digest }}
{{- printf "%s@%s" $tools.repository $tools.digest }}
{{- else }}
{{- printf "%s:%s" $tools.repository (required "toolsImage.tag or toolsImage.digest is required with toolsImage.repository" $tools.tag) }}
{{- end }}
{{- end }}

{{/*
The three servers: values key -> component name, binary, and the
MononokeService it loads the deployment as.
*/}}
{{- define "mononoke.serverKinds" -}}
mononoke: {component: mononoke, binary: mononoke, service: SLAPI_SERVER}
gitServer: {component: git-server, binary: git_server, service: GIT_SERVER}
lfsServer: {component: lfs-server, binary: lfs_server, service: LFS_SERVER}
{{- end }}

{{/* A ConfigMap key for a bundle path: keys cannot hold "/". */}}
{{- define "mononoke.configKey" -}}
{{- . | replace "/" "__" }}
{{- end }}

{{/*
The ConfigMap holding the config bundle, named by the bundle's digest: a
changed bundle is a new object, which only new pods mount.
*/}}
{{- define "mononoke.configMapName" -}}
{{ include "mononoke.fullname" . }}-config-{{ toJson .Values.configBundle.files | sha256sum | trunc 10 }}
{{- end }}

{{/* The Secret holding the token file, if token login by file is on. */}}
{{- define "mononoke.tokenSecretName" -}}
{{- if .Values.auth.tokenSecretName -}}
{{ .Values.auth.tokenSecretName }}
{{- else if .Values.development.token.enabled -}}
{{ include "mononoke.fullname" . }}-dev-auth
{{- end }}
{{- end }}

{{/* Whether the servers have token login. Renders "true" or nothing. */}}
{{- define "mononoke.tokenLogin" -}}
{{- if or (include "mononoke.tokenSecretName" .) .Values.auth.oidc -}}
true
{{- end }}
{{- end }}

{{/* Whether callers can log in at all. Renders "true" or nothing. */}}
{{- define "mononoke.hasLogin" -}}
{{- if or (include "mononoke.tokenLogin" .) .Values.tls.clientCertificates -}}
true
{{- end }}
{{- end }}

{{/* Whether a service is reachable from outside the cluster by itself. */}}
{{- define "mononoke.anyExposedService" -}}
{{- range $name, $kind := include "mononoke.serverKinds" . | fromYaml }}
{{- $svc := index $.Values.services $name }}
{{- if and $svc.enabled (ne $svc.service.type "ClusterIP") }}true{{ end }}
{{- end }}
{{- end }}

{{/*
Whether the kubelet can GET /health_check on the serving port: not from a
server that requires a client certificate. Renders "true" or nothing.
*/}}
{{- define "mononoke.httpProbe" -}}
{{- if not .Values.tls.clientCertificates -}}
true
{{- end }}
{{- end }}

{{/* The flags every server and tool takes to load the config bundle. */}}
{{- define "mononoke.configArgs" -}}
{{- $root := .Values.common.configRoot -}}
- --config
- {{ printf "%s/config" $root }}
- --deployment
- {{ .Values.configBundle.deployment | quote }}
- --local-configerator-path
- {{ printf "%s/configerator" $root }}
- --just-knobs-config-path
- just_knobs.json
- --acl-file
- {{ printf "%s/acls.json" $root }}
{{- end }}

{{/*
The cache flags of a program: an in-process cache of cacheSizeGb GiB, or
none. The cache is in the pod's memory, so its size counts against the
memory limit.
*/}}
{{- define "mononoke.cacheArgs" -}}
{{- if gt (float64 (default 0 .cacheSizeGb)) 0.0 }}
- --cache-mode=local-only
- {{ printf "--cache-size-gb=%v" .cacheSizeGb }}
{{- else }}
- --cache-mode=disabled
{{- end }}
{{- end }}

{{/* A memory quantity in Mi, when it is written in Gi or Mi; else nothing. */}}
{{- define "mononoke.memoryMi" -}}
{{- $quantity := toString . -}}
{{- if regexMatch "^[0-9]+(\\.[0-9]+)?Gi$" $quantity -}}
{{- mulf (float64 (trimSuffix "Gi" $quantity)) 1024.0 -}}
{{- else if regexMatch "^[0-9]+(\\.[0-9]+)?Mi$" $quantity -}}
{{- float64 (trimSuffix "Mi" $quantity) -}}
{{- end -}}
{{- end }}

{{/*
Fails when a cache does not fit its container: the memory limit must hold
the cache and 512Mi for the program itself.
*/}}
{{- define "mononoke.checkCacheFits" -}}
{{- $cache := mulf (float64 (default 0 .cacheSizeGb)) 1024.0 -}}
{{- $limit := include "mononoke.memoryMi" (dig "limits" "memory" "" (default dict .resources)) -}}
{{- if and (gt $cache 0.0) $limit }}
{{- if gt (addf $cache 512.0) (float64 $limit) }}
{{- fail (printf "%s: a cache of %v GiB does not fit under resources.limits.memory (%s): the cache is in the container's memory, beside at least 512Mi for the program. Raise the limit or lower cacheSizeGb" .where .cacheSizeGb (dig "limits" "memory" "" .resources)) }}
{{- end }}
{{- end }}
{{- end }}

{{- define "mononoke.tlsDir" -}}
{{ .Values.common.tlsDir }}
{{- end }}

{{/* Seconds a pod of a server gets between deletion and SIGKILL. */}}
{{- define "mononoke.terminationGracePeriod" -}}
{{- add (int .root.Values.common.preStopSleepSeconds) (int .svc.shutdownGracePeriodSeconds) (int .svc.shutdownTimeoutSeconds) 10 }}
{{- end }}

{{/* The database the migration connects to: the development one if enabled. */}}
{{- define "mononoke.databaseHost" -}}
{{- if .Values.database.host }}
{{- .Values.database.host }}
{{- else if .Values.development.mysql.enabled }}
{{- include "mononoke.fullname" . }}-dev-mysql
{{- end }}
{{- end }}

{{- define "mononoke.databaseSecretName" -}}
{{- if .Values.database.secretName }}
{{- .Values.database.secretName }}
{{- else if .Values.development.mysql.enabled }}
{{- include "mononoke.fullname" . }}-dev-mysql
{{- end }}
{{- end }}

{{/* The database credentials, as files. */}}
{{- define "mononoke.databaseVolume" -}}
{{- if include "mononoke.databaseSecretName" . }}
- name: database
  secret:
    secretName: {{ include "mononoke.databaseSecretName" . }}
    items:
      - {key: {{ .Values.database.usernameKey }}, path: username}
      - {key: {{ .Values.database.passwordKey }}, path: password}
{{- if .Values.database.caSecretName }}
- name: database-ca
  secret:
    secretName: {{ .Values.database.caSecretName }}
    items:
      - {key: {{ .Values.database.caKey }}, path: ca.crt}
{{- end }}
{{- end }}
{{- end }}

{{- define "mononoke.databaseVolumeMounts" -}}
{{- if include "mononoke.databaseSecretName" . }}
- name: database
  mountPath: {{ .Values.common.secretsDir }}/database
  readOnly: true
{{- if .Values.database.caSecretName }}
- name: database-ca
  mountPath: {{ .Values.common.secretsDir }}/database-ca
  readOnly: true
{{- end }}
{{- end }}
{{- end }}

{{/* Volumes every pod that loads the config bundle needs. */}}
{{- define "mononoke.configVolumes" -}}
- name: config
  configMap:
    name: {{ include "mononoke.configMapName" . }}
    items:
      {{- range $path := keys .Values.configBundle.files | sortAlpha }}
      - key: {{ include "mononoke.configKey" $path | quote }}
        path: {{ $path | quote }}
      {{- end }}
- name: {{ include "mononoke.fullname" . }}-tmp
  emptyDir:
    sizeLimit: {{ .Values.common.tmpSizeLimit }}
{{- with include "mononoke.databaseVolume" . | trim }}
{{ . }}
{{- end }}
{{- end }}

{{- define "mononoke.configVolumeMounts" -}}
- name: config
  mountPath: {{ .Values.common.configRoot }}
  readOnly: true
- name: {{ include "mononoke.fullname" . }}-tmp
  mountPath: /tmp
{{- with include "mononoke.databaseVolumeMounts" . | trim }}
{{ . }}
{{- end }}
{{- end }}

{{/* The database that holds a group of tables: (dict "root" $ "which" "main"). */}}
{{- define "mononoke.databaseName" -}}
{{- if eq .which "bookmarks" -}}
{{ .root.Values.database.bookmarksName | default (printf "%s_bookmarks" .root.Values.database.name) }}
{{- else if eq .which "main" -}}
{{ .root.Values.database.name }}
{{- else -}}
{{ fail (printf "migrations.groups: %q is neither main nor bookmarks" .which) }}
{{- end }}
{{- end }}

{{/* How the servers' MySQL connector is told about TLS: the environment. */}}
{{- define "mononoke.serverEnv" -}}
{{- if .Values.database.tlsMode }}
- name: MONONOKE_MYSQL_TLS_MODE
  value: {{ .Values.database.tlsMode | quote }}
{{- end }}
{{- if .Values.database.caSecretName }}
- name: MONONOKE_MYSQL_TLS_CA
  value: {{ .Values.common.secretsDir }}/database-ca/ca.crt
{{- end }}
{{- if .Values.database.poolMax }}
- name: MONONOKE_MYSQL_POOL_MAX
  value: {{ .Values.database.poolMax | quote }}
{{- end }}
{{- with .Values.common.extraEnv }}
{{ toYaml . }}
{{- end }}
{{- end }}

{{/* The Secret with the credentials of a user that may change the schema, if it is not the servers'. */}}
{{- define "mononoke.adminSecretName" -}}
{{- if .Values.migrations.secretName -}}
{{ .Values.migrations.secretName }}
{{- else if and .Values.development.mysql.enabled (not .Values.database.secretName) -}}
{{ include "mononoke.fullname" . }}-dev-mysql-admin
{{- end }}
{{- end }}

{{/* The volumes of mononoke-migrate besides the servers' credentials. */}}
{{- define "mononoke.migrateVolumes" -}}
{{- if include "mononoke.adminSecretName" . }}
- name: database-admin
  secret:
    secretName: {{ include "mononoke.adminSecretName" . }}
    items:
      - {key: {{ .Values.database.usernameKey }}, path: username}
      - {key: {{ .Values.database.passwordKey }}, path: password}
{{- end }}
{{- if .Values.migrations.schemaConfigMap }}
- name: schema
  configMap:
    name: {{ .Values.migrations.schemaConfigMap }}
{{- end }}
{{- end }}

{{- define "mononoke.migrateVolumeMounts" -}}
{{- if include "mononoke.adminSecretName" . }}
- name: database-admin
  mountPath: {{ .Values.common.secretsDir }}/database-admin
  readOnly: true
{{- end }}
{{- if .Values.migrations.schemaConfigMap }}
- name: schema
  mountPath: /schema
  readOnly: true
{{- end }}
{{- end }}

{{/* Environment and arguments of mononoke-migrate. */}}
{{- define "mononoke.migrateEnv" -}}
- name: MYSQL_HOST
  value: {{ required "database.host is required unless migrations.mode is disabled" (include "mononoke.databaseHost" .) | quote }}
- name: MYSQL_PORT
  value: {{ .Values.database.port | quote }}
{{- $credentials := ternary "database-admin" "database" (ne (include "mononoke.adminSecretName" .) "") }}
- name: MYSQL_USER_FILE
  value: {{ .Values.common.secretsDir }}/{{ $credentials }}/username
- name: MYSQL_PASSWORD_FILE
  value: {{ .Values.common.secretsDir }}/{{ $credentials }}/password
{{- if .Values.database.tlsMode }}
- name: MYSQL_TLS_MODE
  value: {{ .Values.database.tlsMode | quote }}
{{- end }}
{{- if .Values.database.caSecretName }}
- name: MYSQL_SSL_CA
  value: {{ .Values.common.secretsDir }}/database-ca/ca.crt
{{- end }}
{{- end }}

{{- define "mononoke.migrateArgs" -}}
- --wait
- {{ .Values.migrations.waitSeconds | quote }}
{{- if .Values.migrations.createDatabases }}
- --create-databases
{{- end }}
{{- if .Values.migrations.schemaConfigMap }}
- --schema-dir
- /schema
{{- end }}
{{- if include "mononoke.adminSecretName" . }}
- --server-user-file
- {{ .Values.common.secretsDir }}/database/username
- --server-password-file
- {{ .Values.common.secretsDir }}/database/password
- --server-privileges
- {{ .Values.migrations.serverPrivileges | quote }}
{{- with .Values.migrations.rotateServerPassword }}
- --rotate-server-password
- {{ . }}
{{- end }}
{{- end }}
{{- range $group := keys .Values.migrations.groups | sortAlpha }}
- {{ $group }}={{ include "mononoke.databaseName" (dict "root" $ "which" (index $.Values.migrations.groups $group)) }}
{{- end }}
{{- end }}

{{/* Checks that must hold for any install. */}}
{{- define "mononoke.validate" -}}
{{- $bundle := .Values.configBundle -}}
{{- $_ := include "mononoke.image" . -}}
{{- $_ := include "mononoke.toolsImage" . -}}
{{- if or (not $bundle.deployment) (not $bundle.files) }}
{{- fail "configBundle is empty: render it with deploy/config/render_config.py --helm-values and pass the file with -f" }}
{{- end }}
{{- if not (hasKey $bundle.files (printf "config/deployments/%s.json" $bundle.deployment)) }}
{{- fail (printf "configBundle has no config/deployments/%s.json" $bundle.deployment) }}
{{- end }}
{{- if not (has .Values.tls.mode (list "server" "loadBalancer")) }}
{{- fail "tls.mode must be server or loadBalancer" }}
{{- end }}
{{- if not .Values.tls.secretName }}
{{- fail "tls.secretName is required: every server serves TLS" }}
{{- end }}

{{- /* Who gets in. */}}
{{- if not (include "mononoke.hasLogin" .) }}
{{- fail "no login is configured: set auth.tokenSecretName, auth.oidc, or tls.clientCertificates" }}
{{- end }}
{{- if and (eq .Values.tls.mode "loadBalancer") .Values.tls.clientCertificates }}
{{- fail "tls.clientCertificates needs tls.mode server: a load balancer that ends the clients' TLS cannot present their certificates to the servers" }}
{{- end }}
{{- $refused := list "--skip-authorization" "--trust-client-cert-header" "--auth-" "--acl-file" "--disable-mtls" "--tls-" }}
{{- range $args := list .Values.common.extraArgs .Values.services.mononoke.extraArgs .Values.services.gitServer.extraArgs .Values.services.lfsServer.extraArgs }}
{{- range $arg := $args }}
{{- range $prefix := $refused }}
{{- if hasPrefix $prefix (toString $arg) }}
{{- fail (printf "extraArgs: %s decides who gets in; the chart sets such flags from auth and tls, and refuses them here" $arg) }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
{{- $exposed := or .Values.ingress.enabled (include "mononoke.anyExposedService" .) }}
{{- if and .Values.development.token.enabled $exposed }}
{{- fail "development.token is a publicly known token: not with an Ingress or a Service that is not ClusterIP" }}
{{- end }}
{{- if and $bundle.development $exposed }}
{{- fail "configBundle was rendered for development: not with an Ingress or a Service that is not ClusterIP" }}
{{- end }}
{{- if and (or .Values.development.mysql.enabled .Values.development.objectStore.enabled) $exposed }}
{{- fail "development.mysql and development.objectStore hold their data in the pod: not with an Ingress or a Service that is not ClusterIP" }}
{{- end }}
{{- /* The servers limit failed logins by client address, so they must see client addresses. */}}
{{- if and (include "mononoke.tokenLogin" .) (eq .Values.tls.mode "server") (ne (toString .Values.auth.failedLoginLimit) "0") }}
{{- range $name, $kind := include "mononoke.serverKinds" . | fromYaml }}
{{- $svc := index $.Values.services $name }}
{{- if and $svc.enabled (has $svc.service.type (list "LoadBalancer" "NodePort")) (ne $svc.service.externalTrafficPolicy "Local") }}
{{- fail (printf "services.%s.service: the servers limit failed logins by client address, which needs externalTrafficPolicy Local (it keeps client addresses), not %q. Set it to Local, or set auth.failedLoginLimit to 0 and limit requests elsewhere" $name $svc.service.externalTrafficPolicy) }}
{{- end }}
{{- end }}
{{- end }}

{{- /* A deployment that must not be reachable from the internet. */}}
{{- if .Values.internalOnly.enabled }}
{{- if .Values.ingress.enabled }}
{{- fail "internalOnly: an Ingress is an application load balancer in front of the servers, which this mode does not have; set ingress.enabled to false" }}
{{- end }}
{{- if eq .Values.tls.mode "loadBalancer" }}
{{- fail "internalOnly: tls.mode loadBalancer is for servers behind a load balancer that ends the clients' TLS; in this mode clients connect to the servers, so tls.mode must be server" }}
{{- end }}
{{- range $name, $kind := include "mononoke.serverKinds" . | fromYaml }}
{{- $svc := index $.Values.services $name }}
{{- if and $svc.enabled (eq $svc.service.type "LoadBalancer") }}
{{- if not $.Values.internalOnly.serviceAnnotations }}
{{- fail "internalOnly.serviceAnnotations is empty: name the annotations that make this cloud create an internal load balancer, as values/gke-private.yaml does" }}
{{- end }}
{{- range $annotation, $value := $.Values.internalOnly.serviceAnnotations }}
{{- if ne (toString (index (default dict $svc.service.annotations) $annotation)) (toString $value) }}
{{- fail (printf "services.%s.service: internalOnly needs the annotation %s: %s on a Service of type LoadBalancer; it is what gives the load balancer a private address and no other" $name $annotation $value) }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
{{- range $peer := .Values.networkPolicy.ingressFrom }}
{{- if has (dig "ipBlock" "cidr" "" $peer) (list "0.0.0.0/0" "::/0") }}
{{- fail "internalOnly: networkPolicy.ingressFrom admits every address; name the ranges of the network that clients come from" }}
{{- end }}
{{- end }}
{{- end }}

{{- /* Servers published to networks that have no route to this one. */}}
{{- if .Values.publish.enabled }}
{{- if not .Values.internalOnly.enabled }}
{{- fail "publish needs internalOnly: a service attachment publishes a server's internal load balancer" }}
{{- end }}
{{- if ne .Values.publish.connectionPreference "ACCEPT_MANUAL" }}
{{- fail (printf "publish.connectionPreference is %s: it must be ACCEPT_MANUAL, with which a consumer connects only if publish.consumers names its project" .Values.publish.connectionPreference) }}
{{- end }}
{{- if not .Values.publish.consumers }}
{{- fail "publish.consumers is empty: name the projects that may connect, or set publish.enabled to false" }}
{{- end }}
{{- $projects := dict }}
{{- range $consumer := .Values.publish.consumers }}
{{- if hasKey $projects $consumer.project }}
{{- fail (printf "publish.consumers names %s twice: a project has one limit" $consumer.project) }}
{{- end }}
{{- $_ := set $projects $consumer.project true }}
{{- end }}
{{- $subnets := dict }}
{{- range $name, $kind := include "mononoke.serverKinds" . | fromYaml }}
{{- $svc := index $.Values.services $name }}
{{- if $svc.enabled }}
{{- if ne $svc.service.type "LoadBalancer" }}
{{- fail (printf "services.%s.service: publish needs a Service of type LoadBalancer, not %s: a service attachment publishes its internal load balancer" $name $svc.service.type) }}
{{- end }}
{{- range $annotation, $value := $.Values.publish.serviceAnnotations }}
{{- if ne (toString (index (default dict $svc.service.annotations) $annotation)) (toString $value) }}
{{- fail (printf "services.%s.service: publish needs the annotation %s: %s on the Service" $name $annotation $value) }}
{{- end }}
{{- end }}
{{- $own := index $.Values.publish.natSubnets $name }}
{{- if not $own }}
{{- fail (printf "publish.natSubnets.%s is empty: name the subnet that connections through this server's attachment arrive from" $name) }}
{{- end }}
{{- range $subnet := $own }}
{{- if hasKey $subnets $subnet }}
{{- fail (printf "publish.natSubnets: %s is named for %s and for %s: a NAT subnet serves one service attachment" $subnet (get $subnets $subnet) $name) }}
{{- end }}
{{- $_ := set $subnets $subnet $name }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}

{{- /* The database and its migration. */}}
{{- if and .Values.development.mysql.enabled (eq .Values.migrations.mode "hook") }}
{{- fail "development.mysql is created with the release, after a pre-install hook would need it: use migrations.mode initContainer" }}
{{- end }}
{{- if not (has .Values.migrations.mode (list "hook" "initContainer" "disabled")) }}
{{- fail "migrations.mode must be hook, initContainer or disabled" }}
{{- end }}
{{- if and (ne .Values.migrations.mode "disabled") (not (include "mononoke.databaseSecretName" .)) }}
{{- fail "database.secretName is required unless migrations.mode is disabled" }}
{{- end }}
{{- if ne .Values.migrations.mode "disabled" }}
{{- range $group := list "production" "commit_graph" "bonsai_hg_mapping" "commit_derived_data_mapping" "bookmarks" }}
{{- if not (hasKey $.Values.migrations.groups $group) }}
{{- fail (printf "migrations.groups has no %s: its tables would not be created. To manage the schema elsewhere, set migrations.mode to disabled" $group) }}
{{- end }}
{{- end }}
{{- end }}
{{- if and .Values.networkPolicy.enabled .Values.database.host (not .Values.networkPolicy.egress.database) }}
{{- fail "networkPolicy.egress.database is required: the servers could not reach database.host" }}
{{- end }}

{{- range $repo, $branch := .Values.configBundle.gitDefaultBranches }}
{{- if or (not (regexMatch "^[A-Za-z0-9._/-]+$" $repo)) (not (regexMatch "^[A-Za-z0-9._/-]+$" (toString $branch))) }}
{{- fail (printf "configBundle.gitDefaultBranches: %s: %s is not a plain repo and branch name" $repo $branch) }}
{{- end }}
{{- end }}
{{- if not (regexMatch "^[A-Za-z0-9._/-]+$" .Values.bootstrap.defaultBranch) }}
{{- fail "bootstrap.defaultBranch must be a plain branch name" }}
{{- end }}
{{- range $name, $kind := include "mononoke.serverKinds" . | fromYaml }}
{{- $svc := index $.Values.services $name }}
{{- if $svc.enabled }}
{{- include "mononoke.checkCacheFits" (dict "where" (printf "services.%s" $name) "cacheSizeGb" $svc.cacheSizeGb "resources" $svc.resources) }}
{{- end }}
{{- end }}
{{- if .Values.adminJob.enabled }}
{{- include "mononoke.checkCacheFits" (dict "where" "adminJob" "cacheSizeGb" .Values.adminJob.cacheSizeGb "resources" .Values.adminJob.resources) }}
{{- end }}
{{- if and .Values.services.lfsServer.enabled (not .Values.services.lfsServer.publicUrl) }}
{{- fail "services.lfsServer.publicUrl is required: the LFS server writes it into the links it returns" }}
{{- end }}
{{- $knobs := index $bundle.files "configerator/just_knobs.json" | default "{}" | fromJson -}}
{{- $grace := index (default dict $knobs.ints) "scm/mononoke:git_server_shutdown_grace_period_secs" -}}
{{- if and .Values.services.gitServer.enabled $grace (gt (int $grace) (int .Values.services.gitServer.shutdownGracePeriodSeconds)) }}
{{- fail (printf "the knob scm/mononoke:git_server_shutdown_grace_period_secs (%d) is longer than services.gitServer.shutdownGracePeriodSeconds (%d): the kubelet would kill git_server before it finished draining" (int $grace) (int .Values.services.gitServer.shutdownGracePeriodSeconds)) }}
{{- end }}

{{- /* Values copied from an example. */}}
{{- if not .Values.allowExampleValues }}
{{- $values := list .Values.image.repository .Values.database.host .Values.services.lfsServer.publicUrl }}
{{- range $name, $host := .Values.ingress.hosts }}{{ $values = append $values $host }}{{ end }}
{{- range $annotation, $value := .Values.serviceAccount.annotations }}{{ $values = append $values $value }}{{ end }}
{{- range $value := $values }}
{{- if regexMatch "example-project|123456789012|(^|[./])example\\.(com|org|net)" (toString $value) }}
{{- fail (printf "%q is a value of the chart's examples: pass the helm_values output of your own Terraform run" $value) }}
{{- end }}
{{- end }}
{{- end }}

{{- /* Secrets the pods mount: checked against the cluster when there is one. */}}
{{- if and .Values.preflight.secrets (lookup "v1" "ServiceAccount" .Release.Namespace "default") }}
{{- $secrets := list .Values.tls.secretName .Values.auth.tokenSecretName .Values.database.secretName .Values.database.caSecretName }}
{{- if ne .Values.migrations.mode "disabled" }}{{ $secrets = append $secrets .Values.migrations.secretName }}{{ end }}
{{- range $secret := $secrets | compact | uniq }}
{{- if not (lookup "v1" "Secret" $.Release.Namespace $secret) }}
{{- fail (printf "the Secret %s does not exist in namespace %s: create it first (the operator README says how), or set preflight.secrets to false" $secret $.Release.Namespace) }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
