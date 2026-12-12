# Variables shared with ../aws have the same name there. Where the clouds
# behave differently, each description says what this one does.

variable "project" {
  description = "The Google Cloud project to create everything in."
  type        = string
}

variable "name" {
  description = "Prefix for the names of the resources. Six to 24 characters: it names service accounts."
  type        = string
  default     = "mononoke"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{4,22}[a-z0-9]$", var.name))
    error_message = "name must be 6 to 24 lowercase letters, digits or hyphens, starting with a letter."
  }
}

variable "region" {
  description = "The region of the cluster, the database and the bucket."
  type        = string
}

variable "cluster_zone" {
  description = "A zone of the region, to run the control plane and the nodes in that one zone. Null runs both across the region's zones, which survives the loss of a zone and costs more."
  type        = string
  default     = null
}

variable "zones" {
  description = "Zones for the nodes of a regional cluster. Empty lets the provider pick the region's zones."
  type        = list(string)
  default     = []
}

variable "labels" {
  description = "Labels (tags) put on every resource that takes them."
  type        = map(string)
  default     = {}
}

variable "network_cidr" {
  description = "Address range of the network's node subnet."
  type        = string
  default     = "10.10.0.0/20"
}

variable "pods_cidr" {
  description = "Secondary range for pods."
  type        = string
  default     = "10.12.0.0/16"
}

variable "services_cidr" {
  description = "Secondary range for Kubernetes services."
  type        = string
  default     = "10.13.0.0/20"
}

variable "control_plane_cidr" {
  description = "A /28 for the private control plane endpoint."
  type        = string
  default     = "172.16.0.0/28"
}

variable "control_plane_access" {
  description = "How kubectl and helm reach the Kubernetes API. authorized_networks: at a public address that admits control_plane_authorized_cidrs only. dns: by the cluster's DNS name, from any address, where Google admits a caller by its IAM identity (the permission container.clusters.connect) and Kubernetes RBAC then applies; the API has no public address, and its private one admits the node and pod ranges and control_plane_authorized_cidrs only."
  type        = string
  default     = "authorized_networks"

  validation {
    condition     = contains(["authorized_networks", "dns"], var.control_plane_access)
    error_message = "control_plane_access must be authorized_networks or dns."
  }
}

variable "control_plane_authorized_cidrs" {
  description = "Address ranges allowed to reach the Kubernetes API by address. With control_plane_access authorized_networks: where kubectl, helm and terraform run; at least one, because nothing else can reach the cluster. With dns: further private ranges for the API's private address, which may be none."
  type        = list(string)
  default     = []

  validation {
    condition     = alltrue([for cidr in var.control_plane_authorized_cidrs : can(cidrhost(cidr, 0))]) && (var.control_plane_access == "dns" || length(var.control_plane_authorized_cidrs) > 0)
    error_message = "Give at least one address range, such as 203.0.113.7/32, or set control_plane_access to dns."
  }
}

variable "enable_nat" {
  description = "Give nodes and pods a way out to the internet, through Cloud NAT. Off, no router and no NAT gateway are created, and nodes and pods reach Google's APIs only, through Private Google Access: image pulls from Artifact Registry, Workload Identity, Cloud Storage, logging and monitoring keep working, and the database is on a private address. What stops is whatever is fetched from the internet: images from other registries, an import from a public Git host, and the keys of an OIDC issuer outside Google."
  type        = bool
  default     = true
}

variable "cluster_logging_components" {
  description = "What the cluster sends to Cloud Logging. WORKLOADS is the servers' stdout and stderr."
  type        = list(string)
  default     = ["SYSTEM_COMPONENTS", "WORKLOADS"]
}

variable "cluster_monitoring_components" {
  description = "What the cluster sends to Cloud Monitoring, beside the metrics that managed Prometheus collects."
  type        = list(string)
  default     = ["SYSTEM_COMPONENTS"]
}

variable "cluster_secrets_encryption" {
  description = "Encrypt Kubernetes Secrets (database passwords, token hashes, TLS keys) with a key in the cloud's key service, on top of disk encryption."
  type        = bool
  default     = true
}

variable "kubernetes_version" {
  description = "Kubernetes minor version, such as 1.32. Null follows the release channel."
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
  default     = "e2-standard-4"
}

variable "node_disk_gb" {
  description = "Boot disk of each node."
  type        = number
  default     = 50
}

variable "node_count_min" {
  description = "Fewest nodes in the cluster, over all zones. The node pool scales between this and node_count_max on its own."
  type        = number
  default     = 3
}

variable "node_count_max" {
  description = "Most nodes in the cluster, over all zones."
  type        = number
  default     = 6
}

variable "database_tier" {
  description = "Size of the database instance. A db-custom-CPUS-MEMORY_MB tier needs database_edition ENTERPRISE."
  type        = string
  default     = "db-custom-4-16384"
}

variable "database_edition" {
  description = "Cloud SQL edition: ENTERPRISE or ENTERPRISE_PLUS. Set here because the service's default for MySQL 8.4 is ENTERPRISE_PLUS, which refuses db-custom tiers."
  type        = string
  default     = "ENTERPRISE"

  validation {
    condition     = contains(["ENTERPRISE", "ENTERPRISE_PLUS"], var.database_edition)
    error_message = "database_edition must be ENTERPRISE or ENTERPRISE_PLUS."
  }
}

variable "database_version" {
  description = "MySQL version, as major.minor."
  type        = string
  default     = "8.4"
}

variable "database_name" {
  description = "The database (schema) of every group of tables but the bookmarks ones. Changing it later would replace the database, which the module refuses."
  type        = string
  default     = "mononoke"
}

variable "database_bookmarks_name" {
  description = "The database of the bookmarks tables, which cannot share the main one. Null: <database_name>_bookmarks. Created here; on AWS the schema migration creates it."
  type        = string
  default     = null
}

variable "database_user" {
  description = "The database user the servers connect as. The schema migration creates it, with the right to read and write rows only; a password for it is generated here."
  type        = string
  default     = "mononoke"
}

variable "database_admin_user" {
  description = "The database user that owns the schema, as which the migration connects. Cloud SQL gives a user made through its API every privilege, from any address; the instance has a private address only."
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

variable "database_zone" {
  description = "The zone the database's primary runs in. Null puts it in cluster_zone, beside a zonal cluster, or leaves the choice to Cloud SQL when the cluster is regional."
  type        = string
  default     = null
}

variable "database_high_availability" {
  description = "Keep a standby in another zone. It doubles the cost of the instance."
  type        = bool
  default     = true
}

variable "database_backup_retention_days" {
  description = "Days of backups to keep. Point-in-time recovery reaches back as far as the transaction logs, which Cloud SQL keeps for at most 7 days in this edition."
  type        = number
  default     = 7

  validation {
    condition     = var.database_backup_retention_days >= 1 && var.database_backup_retention_days <= 35
    error_message = "Keep between 1 and 35 days: point-in-time recovery needs backups."
  }
}

variable "database_final_backup_retention_days" {
  description = "Days the backup taken when the instance is deleted is kept."
  type        = number
  default     = 30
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
  description = "Have the database service refuse to delete the instance, whoever asks, and Terraform leave the databases and the admin user in place rather than drop them. The instance and its databases also carry prevent_destroy, so destroying them takes editing the module as well."
  type        = bool
  default     = true
}

variable "bucket_force_destroy" {
  description = "Let Terraform delete every object and every version when the bucket is destroyed. Off, a bucket that holds anything cannot be destroyed. The bucket also carries prevent_destroy, so destroying it takes editing the module as well."
  type        = bool
  default     = false
}

variable "bucket_name" {
  description = "Name of the blob bucket. Null derives one from the project and name."
  type        = string
  default     = null
}

variable "bucket_noncurrent_version_retention_days" {
  description = "Days an overwritten or deleted object version is kept."
  type        = number
  default     = 30
}

variable "bucket_soft_delete_retention_days" {
  description = "Days a deleted object or version can still be restored by someone with the right to. The servers' identity can delete versions here, which it cannot on AWS, so this is what stands behind a compromised server. 7 to 90."
  type        = number
  default     = 30

  validation {
    condition     = var.bucket_soft_delete_retention_days >= 7 && var.bucket_soft_delete_retention_days <= 90
    error_message = "Soft delete keeps objects for 7 to 90 days."
  }
}

variable "image_repository_name" {
  description = "Name of the container image repository to create. Its tags cannot be moved once pushed."
  type        = string
  default     = "mononoke"
}

variable "domain" {
  description = "Domain the servers are reached under: sl.DOMAIN, git.DOMAIN and lfs.DOMAIN. With load_balancer internal the module makes a private DNS zone for it, which answers for every name under the domain inside the network: give the deployment a domain of its own."
  type        = string
}

variable "dns_zone" {
  description = "The Cloud DNS managed zone to create the three host names in. Null creates no records: create them yourself from the dns_records output, or the certificate is never issued. Not with load_balancer internal, which makes its own zone."
  type        = string
  default     = null

  validation {
    condition     = var.dns_zone == null || var.load_balancer != "internal"
    error_message = "With load_balancer internal the module makes a private zone for the domain: leave dns_zone unset."
  }
}

variable "load_balancer" {
  description = "application: one HTTPS load balancer, made by the cluster from the chart's Ingress, ends the clients' TLS and connects to the servers over TLS again. network: one passthrough load balancer per server, made by the cluster from the chart's Services; the servers end TLS with a certificate you supply. internal: as network, but each load balancer has a private address of the node subnet and no other, and the host names are in a private DNS zone that only this network sees: the servers are reached from inside the network only."
  type        = string
  default     = "application"

  validation {
    condition     = contains(["application", "network", "internal"], var.load_balancer)
    error_message = "load_balancer must be application, network or internal."
  }
}

variable "load_balancer_rate_limit" {
  description = "Requests one client address may make per minute through the application load balancer; more are answered 429. Behind that load balancer the servers cannot tell clients apart, so their own limit on failed logins is off and this stands in for it. 0 sets no limit. Not used with load_balancer network or internal: clients keep their addresses there, and the servers' own limit applies."
  type        = number
  default     = 3000
}

variable "internal_client_cidrs" {
  description = "With load_balancer internal: further address ranges that may reach the servers, beside the node and pod ranges: other subnets of the network, and networks connected to it."
  type        = list(string)
  default     = []

  validation {
    condition     = alltrue([for cidr in var.internal_client_cidrs : can(cidrhost(cidr, 0))])
    error_message = "Give address ranges, such as 10.20.0.0/16."
  }
}

variable "psc_consumer_projects" {
  description = "With load_balancer internal: publish the servers to networks that have no route to this one, through a Private Service Connect service attachment per server. Each key is a project that may connect, by ID or number; its value is the most endpoints that project may have connected to one server. Empty publishes nothing. The cluster makes the attachments from the chart's objects; this module makes their NAT subnets, admits those subnets' ranges to the servers, and passes the projects on to the chart."
  type        = map(number)
  default     = {}

  validation {
    condition     = length(var.psc_consumer_projects) == 0 || var.load_balancer == "internal"
    error_message = "Publishing through Private Service Connect needs load_balancer internal: a service attachment publishes an internal load balancer."
  }

  validation {
    condition     = alltrue([for project in keys(var.psc_consumer_projects) : can(regex("^[a-z0-9][a-z0-9.:-]*[a-z0-9]$", project))])
    error_message = "Each key must be a project ID or a project number."
  }

  validation {
    condition     = alltrue([for limit in values(var.psc_consumer_projects) : limit >= 1 && floor(limit) == limit])
    error_message = "Each limit must be a whole number of endpoints, 1 or more."
  }
}

variable "psc_nat_cidr" {
  description = "With psc_consumer_projects: the range that connections through the service attachments arrive from, in place of the clients' own addresses. It is split into four equal parts: a NAT subnet for each server's attachment, as a NAT subnet serves one attachment, and one part to spare. Each connected endpoint takes one address of its server's subnet, which has four fewer than its size. It must not overlap any other range of the network, the range reserved for the database's peering included."
  type        = string
  default     = "10.14.0.0/22"

  validation {
    condition     = can(cidrhost(var.psc_nat_cidr, 0)) && can(tonumber(split("/", var.psc_nat_cidr)[1]) <= 27 ? true : tobool("too small"))
    error_message = "psc_nat_cidr must be an IPv4 range of /27 or larger, such as 10.14.0.0/22: each of its four parts is a subnet."
  }
}

variable "enable_apis" {
  description = "Enable the Google Cloud APIs the module uses. The Service Usage and Cloud Resource Manager APIs must be on before the first apply either way."
  type        = bool
  default     = true
}
