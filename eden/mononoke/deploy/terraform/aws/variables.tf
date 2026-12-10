# Variables shared with ../gcp have the same name there. Where the clouds
# behave differently, each description says what this one does.

variable "name" {
  description = "Prefix for the names of the resources. Six to 24 characters."
  type        = string
  default     = "mononoke"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{4,22}[a-z0-9]$", var.name))
    error_message = "name must be 6 to 24 lowercase letters, digits or hyphens, starting with a letter."
  }
}

variable "region" {
  description = "The region of the cluster, the database and the bucket. Must be the provider's region."
  type        = string
}

variable "zones" {
  description = "Availability zones to use. Empty takes the region's first three. Each gets a NAT gateway."
  type        = list(string)
  default     = []
}

variable "labels" {
  description = "Labels (tags) put on every resource that takes them."
  type        = map(string)
  default     = {}
}

variable "network_cidr" {
  description = "Address range of the network. Subnets are carved out of it."
  type        = string
  default     = "10.10.0.0/16"
}

variable "control_plane_authorized_cidrs" {
  description = "Address ranges allowed to reach the Kubernetes API: where kubectl, helm and terraform run. There is no default, because without one nothing outside the network can reach the cluster."
  type        = list(string)

  validation {
    condition     = length(var.control_plane_authorized_cidrs) > 0 && alltrue([for cidr in var.control_plane_authorized_cidrs : can(cidrhost(cidr, 0))])
    error_message = "Give at least one address range, such as 203.0.113.7/32."
  }
}

variable "cluster_secrets_encryption" {
  description = "Encrypt Kubernetes Secrets (database passwords, token hashes, TLS keys) with a key in the cloud's key service, on top of disk encryption. It cannot be turned off again without replacing the cluster."
  type        = bool
  default     = true
}

variable "kubernetes_version" {
  description = "Kubernetes minor version, such as 1.32. Null takes the service's default."
  type        = string
  default     = null
}

variable "kubernetes_namespace" {
  description = "The namespace the chart is installed in."
  type        = string
  default     = "mononoke"
}

variable "kubernetes_service_account" {
  description = "The Kubernetes service account the servers run as."
  type        = string
  default     = "mononoke"
}

variable "kubernetes_database_secret" {
  description = "Name of the Kubernetes Secret that holds the credentials of database_user."
  type        = string
  default     = "mononoke-database"
}

variable "kubernetes_database_admin_secret" {
  description = "Name of the Kubernetes Secret that holds the credentials of database_admin_user."
  type        = string
  default     = "mononoke-database-admin"
}

variable "node_machine_type" {
  description = "Machine type of the nodes."
  type        = string
  default     = "m7i.xlarge"
}

variable "node_disk_gb" {
  description = "Boot disk of each node."
  type        = number
  default     = 50
}

variable "node_count_min" {
  description = "Fewest nodes in the cluster, over all zones. Nothing here scales the node group: it stays at this size unless you install a cluster autoscaler, which on GCP is built in."
  type        = number
  default     = 3
}

variable "node_count_max" {
  description = "Most nodes in the cluster, over all zones: the limit an autoscaler you install may grow the node group to."
  type        = number
  default     = 6
}

variable "database_tier" {
  description = "Size of the database instance."
  type        = string
  default     = "db.m7g.xlarge"
}

variable "database_version" {
  description = "MySQL version, as major.minor."
  type        = string
  default     = "8.4"
}

variable "database_name" {
  description = "The database (schema) of every group of tables but the bookmarks ones. Changing it later would replace the instance, which the module refuses."
  type        = string
  default     = "mononoke"
}

variable "database_bookmarks_name" {
  description = "The database of the bookmarks tables, which cannot share the main one. Null: <database_name>_bookmarks. RDS creates one database with an instance, so the schema migration creates this one; on GCP it is created here."
  type        = string
  default     = null
}

variable "database_user" {
  description = "The database user the servers connect as. The schema migration creates it, with the right to read and write rows only; a password for it is generated here."
  type        = string
  default     = "mononoke"
}

variable "database_admin_user" {
  description = "The database user that owns the schema, as which the migration connects: the instance's master user, reachable only from the cluster."
  type        = string
  default     = "mononoke_admin"
}

variable "database_instance_name" {
  description = "The name of the database instance. Null: the value of name. For adopting an instance restored under another name."
  type        = string
  default     = null
}

variable "database_admin_password_version" {
  description = "Raise by one to give database_admin_user a new password, set on the user and written to the secret store. No Terraform state ever holds it."
  type        = number
  default     = 1
}

variable "database_password_version" {
  description = "Raise by one to generate a new password for database_user in the secret store. Terraform does not make that user: the chart's migration sets the password (migrations.rotateServerPassword)."
  type        = number
  default     = 1
}

variable "database_max_connections" {
  description = "Connections the database accepts. The servers may open pods x 2 databases x 2 pools x the chart's database.poolMax."
  type        = number
  default     = 2000
}

variable "database_storage_gb" {
  description = "Initial storage of the database instance; it grows on its own."
  type        = number
  default     = 100
}

variable "database_high_availability" {
  description = "Keep a standby in another zone. It doubles the cost of the instance."
  type        = bool
  default     = true
}

variable "database_backup_retention_days" {
  description = "Days of automated backups and transaction logs to keep; point-in-time recovery reaches back as far."
  type        = number
  default     = 7

  validation {
    condition     = var.database_backup_retention_days >= 1 && var.database_backup_retention_days <= 35
    error_message = "Keep between 1 and 35 days: point-in-time recovery needs backups."
  }
}

variable "database_require_tls" {
  description = "Refuse database connections that are not encrypted."
  type        = bool
  default     = true
}

variable "cluster_deletion_protection" {
  description = "Refuse to destroy or replace the cluster. Turning it off touches neither the database nor the bucket."
  type        = bool
  default     = true
}

variable "database_deletion_protection" {
  description = "Have the database service refuse to delete the instance, whoever asks. A deletion always takes a final snapshot and keeps the automated backups. The instance also carries prevent_destroy, so destroying it takes editing the module as well."
  type        = bool
  default     = true
}

variable "bucket_force_destroy" {
  description = "Let Terraform delete every object and every version when the bucket is destroyed. Off, a bucket that holds anything cannot be destroyed. The bucket also carries prevent_destroy, so destroying it takes editing the module as well."
  type        = bool
  default     = false
}

variable "bucket_name" {
  description = "Name of the blob bucket. Null derives one from the account and name."
  type        = string
  default     = null
}

variable "bucket_noncurrent_version_retention_days" {
  description = "Days an overwritten or deleted object version is kept. The servers' identity cannot delete versions here, which it can on GCP."
  type        = number
  default     = 30
}

variable "image_repository_name" {
  description = "Name of the container image repository to create. Its tags cannot be moved once pushed."
  type        = string
  default     = "mononoke"
}

variable "domain" {
  description = "Domain the servers are reached under: sl.DOMAIN, git.DOMAIN and lfs.DOMAIN. This module creates no records for them: the load balancers get their addresses only when the chart is installed, so point the names at them afterwards."
  type        = string
}

variable "certificate_validation_zone_id" {
  description = "The Route 53 hosted zone id to validate the load balancer's certificate in. Null leaves validation to you: the certificate is not usable until it is done. Unlike GCP's dns_zone, this creates no host records."
  type        = string
  default     = null
}

variable "load_balancer" {
  description = "application: one HTTPS load balancer ends the clients' TLS and connects to the servers over TLS again. network: one passthrough load balancer per server; the servers end TLS with a certificate you supply. Either way this module creates no load balancer and does not install the AWS Load Balancer Controller, which makes them from the chart's Ingress and Services: install it before the chart, or nothing listens."
  type        = string
  default     = "application"

  validation {
    condition     = contains(["application", "network"], var.load_balancer)
    error_message = "load_balancer must be application or network."
  }
}

variable "load_balancer_rate_limit" {
  description = "Requests one client address may make per minute through the application load balancer; more are answered 429. Behind that load balancer the servers cannot tell clients apart, so their own limit on failed logins is off and this stands in for it. 0 sets no limit. At least 10."
  type        = number
  default     = 3000

  validation {
    condition     = var.load_balancer_rate_limit == 0 || var.load_balancer_rate_limit >= 10
    error_message = "The web ACL's smallest limit is 10 requests."
  }
}
