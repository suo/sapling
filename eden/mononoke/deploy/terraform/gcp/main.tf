locals {
  hostnames = {
    mononoke  = "sl.${var.domain}"
    gitServer = "git.${var.domain}"
    lfsServer = "lfs.${var.domain}"
  }
  # The chart's name for each server.
  components = {
    mononoke  = "mononoke"
    gitServer = "git-server"
    lfsServer = "lfs-server"
  }
  bucket_name             = coalesce(var.bucket_name, "${var.project}-${var.name}-blobs")
  database_bookmarks_name = coalesce(var.database_bookmarks_name, "${var.database_name}_bookmarks")
  # Where the chart mounts the database credentials.
  database_secret_dir = "/etc/mononoke/secrets/database"
  # One zone, or the region.
  cluster_location = coalesce(var.cluster_zone, var.region)
  # A regional cluster's nodes are in three zones unless zones says otherwise.
  node_zone_count = var.cluster_zone != null ? 1 : length(var.zones) > 0 ? length(var.zones) : 3
  # Per zone, at creation.
  node_pool_initial_count = ceil(var.node_count_min / local.node_zone_count)
  application_lb          = var.load_balancer == "application"
  internal_lb             = var.load_balancer == "internal"
  dns_access              = var.control_plane_access == "dns"
  # Where clients of internal load balancers may come from.
  internal_client_cidrs = distinct(concat([var.network_cidr, var.pods_cidr], var.internal_client_cidrs))
  # Whether the servers are published to other networks.
  published = local.internal_lb && length(var.psc_consumer_projects) > 0
  # The NAT range of each server's service attachment: the first three
  # quarters of psc_nat_cidr, in this order.
  psc_nat_cidrs = {
    for index, key in ["mononoke", "gitServer", "lfsServer"] : key => cidrsubnet(var.psc_nat_cidr, 2, index)
  }
  # Which private addresses reach the Kubernetes API's private address.
  control_plane_private_cidrs = distinct(concat([var.network_cidr, var.pods_cidr], var.control_plane_authorized_cidrs))
  apis = var.enable_apis ? toset([
    "artifactregistry.googleapis.com",
    "cloudkms.googleapis.com",
    "cloudresourcemanager.googleapis.com",
    "compute.googleapis.com",
    "container.googleapis.com",
    "dns.googleapis.com",
    "iam.googleapis.com",
    "iamcredentials.googleapis.com",
    "secretmanager.googleapis.com",
    "servicenetworking.googleapis.com",
    "sqladmin.googleapis.com",
    "storage.googleapis.com",
  ]) : toset([])
}

data "google_project" "this" {
  project_id = var.project
}

resource "google_project_service" "apis" {
  for_each = local.apis

  project            = var.project
  service            = each.key
  disable_on_destroy = false
}

# An API answers "has not been used" for a while after it is enabled.
resource "time_sleep" "apis" {
  create_duration = var.enable_apis ? "90s" : "0s"

  depends_on = [google_project_service.apis]
}

# Network: one subnet for nodes with ranges for pods and services, outbound
# access through NAT unless enable_nat is off, and a peering range for the
# database's private address. Nodes have no external address: they reach
# Google's APIs through Private Google Access, which needs the network's
# default route, and everything else through NAT.

resource "google_compute_network" "this" {
  project                 = var.project
  name                    = var.name
  auto_create_subnetworks = false

  depends_on = [time_sleep.apis]
}

resource "google_compute_subnetwork" "nodes" {
  project                  = var.project
  name                     = "${var.name}-nodes"
  region                   = var.region
  network                  = google_compute_network.this.id
  ip_cidr_range            = var.network_cidr
  private_ip_google_access = true

  secondary_ip_range {
    range_name    = "pods"
    ip_cidr_range = var.pods_cidr
  }

  secondary_ip_range {
    range_name    = "services"
    ip_cidr_range = var.services_cidr
  }
}

# Published servers: connections through a server's service attachment
# arrive from addresses of its NAT subnet, one address for each endpoint
# that a consumer has connected. A NAT subnet serves one attachment and
# nothing else.
resource "google_compute_subnetwork" "psc_nat" {
  for_each = local.published ? local.psc_nat_cidrs : {}

  project       = var.project
  name          = "${var.name}-psc-${local.components[each.key]}"
  region        = var.region
  network       = google_compute_network.this.id
  ip_cidr_range = each.value
  purpose       = "PRIVATE_SERVICE_CONNECT"

  lifecycle {
    precondition {
      condition     = sum(concat([0], values(var.psc_consumer_projects))) <= pow(2, 32 - tonumber(split("/", each.value)[1])) - 4
      error_message = "The limits of psc_consumer_projects add up to more endpoints than a NAT subnet has addresses: each server's subnet is a quarter of psc_nat_cidr, less four addresses. Give psc_nat_cidr a larger range, or lower the limits."
    }
  }
}

resource "google_compute_router" "this" {
  count = var.enable_nat ? 1 : 0

  project = var.project
  name    = var.name
  region  = var.region
  network = google_compute_network.this.id
}

resource "google_compute_router_nat" "this" {
  count = var.enable_nat ? 1 : 0

  project                            = var.project
  name                               = var.name
  region                             = var.region
  router                             = google_compute_router.this[0].name
  nat_ip_allocate_option             = "AUTO_ONLY"
  source_subnetwork_ip_ranges_to_nat = "ALL_SUBNETWORKS_ALL_IP_RANGES"
}

resource "google_compute_global_address" "service_networking" {
  project       = var.project
  name          = "${var.name}-service-networking"
  purpose       = "VPC_PEERING"
  address_type  = "INTERNAL"
  prefix_length = 20
  network       = google_compute_network.this.id
}

resource "google_service_networking_connection" "this" {
  network                 = google_compute_network.this.id
  service                 = "servicenetworking.googleapis.com"
  reserved_peering_ranges = [google_compute_global_address.service_networking.name]
  # Deleting the peering fails while the service still holds addresses in
  # it; leave it to go with the network.
  deletion_policy = "ABANDON"

  depends_on = [time_sleep.apis]
}

# Cluster: private nodes, Workload Identity, one autoscaled node pool.

resource "google_service_account" "nodes" {
  project      = var.project
  account_id   = "${var.name}-nodes"
  display_name = "Nodes of the ${var.name} cluster"
}

resource "google_project_iam_member" "nodes" {
  for_each = toset([
    "roles/logging.logWriter",
    "roles/monitoring.metricWriter",
    "roles/monitoring.viewer",
    "roles/stackdriver.resourceMetadata.writer",
  ])

  project = var.project
  role    = each.key
  member  = google_service_account.nodes.member
}

# Nodes pull images from this repository only.
resource "google_artifact_registry_repository_iam_member" "nodes" {
  project    = var.project
  location   = google_artifact_registry_repository.images.location
  repository = google_artifact_registry_repository.images.name
  role       = "roles/artifactregistry.reader"
  member     = google_service_account.nodes.member
}

# The key Kubernetes Secrets are encrypted with.
resource "google_kms_key_ring" "this" {
  count = var.cluster_secrets_encryption ? 1 : 0

  project  = var.project
  name     = var.name
  location = var.region

  depends_on = [time_sleep.apis]
}

resource "google_kms_crypto_key" "cluster_secrets" {
  count = var.cluster_secrets_encryption ? 1 : 0

  name            = "cluster-secrets"
  key_ring        = google_kms_key_ring.this[0].id
  rotation_period = "7776000s"
  labels          = var.labels

  # Without the key the cluster cannot read its Secrets.
  lifecycle {
    prevent_destroy = true
  }
}

resource "google_kms_crypto_key_iam_member" "cluster_secrets" {
  count = var.cluster_secrets_encryption ? 1 : 0

  crypto_key_id = google_kms_crypto_key.cluster_secrets[0].id
  role          = "roles/cloudkms.cryptoKeyEncrypterDecrypter"
  member        = "serviceAccount:service-${data.google_project.this.number}@container-engine-robot.iam.gserviceaccount.com"
}

resource "google_container_cluster" "this" {
  project  = var.project
  name     = var.name
  location = local.cluster_location

  node_locations      = var.cluster_zone == null && length(var.zones) > 0 ? var.zones : null
  min_master_version  = var.kubernetes_version
  deletion_protection = var.cluster_deletion_protection
  resource_labels     = var.labels

  network         = google_compute_network.this.id
  subnetwork      = google_compute_subnetwork.nodes.id
  networking_mode = "VPC_NATIVE"
  # Dataplane V2 enforces NetworkPolicy, which the chart relies on.
  datapath_provider = "ADVANCED_DATAPATH"
  # Internal load balancers made from the chart's Services send only to the
  # nodes that run a server. Once on, a cluster cannot turn it off.
  enable_l4_ilb_subsetting = local.internal_lb ? true : null

  # The default pool is replaced by the managed one below. Until it is
  # removed it runs one node per zone, which counts against the CPU quota.
  remove_default_node_pool = true
  initial_node_count       = 1

  # That temporary pool runs as the nodes' account as well, not as the
  # project's default account, which may hold no role.
  node_config {
    machine_type    = var.node_machine_type
    disk_size_gb    = var.node_disk_gb
    service_account = google_service_account.nodes.email
    oauth_scopes    = ["https://www.googleapis.com/auth/cloud-platform"]

    workload_metadata_config {
      mode = "GKE_METADATA"
    }

    shielded_instance_config {
      enable_secure_boot          = true
      enable_integrity_monitoring = true
    }
  }

  ip_allocation_policy {
    cluster_secondary_range_name  = "pods"
    services_secondary_range_name = "services"
  }

  # authorized_networks: the API has a public address. dns: a private one
  # only.
  private_cluster_config {
    enable_private_nodes    = true
    enable_private_endpoint = local.dns_access
    master_ipv4_cidr_block  = var.control_plane_cidr
  }

  # authorized_networks: the public address admits only these ranges, and
  # not other Google Cloud customers' addresses. dns: the private address
  # admits the nodes, the pods and the ranges given, and nothing else.
  master_authorized_networks_config {
    gcp_public_cidrs_access_enabled      = false
    private_endpoint_enforcement_enabled = local.dns_access ? true : null

    dynamic "cidr_blocks" {
      for_each = local.dns_access ? local.control_plane_private_cidrs : var.control_plane_authorized_cidrs

      content {
        cidr_block = cidr_blocks.value
      }
    }
  }

  # dns: kubectl and helm reach the API by the cluster's DNS name, from any
  # address. Google admits a caller by its IAM identity
  # (container.clusters.connect) before Kubernetes RBAC sees the request;
  # client certificates and service account tokens are not accepted there.
  dynamic "control_plane_endpoints_config" {
    for_each = local.dns_access ? [1] : []

    content {
      dns_endpoint_config {
        allow_external_traffic    = true
        enable_k8s_certs_via_dns  = false
        enable_k8s_tokens_via_dns = false
      }

      ip_endpoints_config {
        enabled = true
      }
    }
  }

  # No client certificate is issued for the cluster.
  master_auth {
    client_certificate_config {
      issue_client_certificate = false
    }
  }

  dynamic "database_encryption" {
    for_each = var.cluster_secrets_encryption ? [1] : []

    content {
      state    = "ENCRYPTED"
      key_name = google_kms_crypto_key.cluster_secrets[0].id
    }
  }

  workload_identity_config {
    workload_pool = "${var.project}.svc.id.goog"
  }

  release_channel {
    channel = "REGULAR"
  }

  # Container stdout and stderr go to Cloud Logging; system and workload
  # metrics to Cloud Monitoring, with managed Prometheus collection.
  logging_config {
    enable_components = var.cluster_logging_components
  }

  monitoring_config {
    enable_components = var.cluster_monitoring_components

    managed_prometheus {
      enabled = true
    }
  }

  # Once the default pool is removed the cluster reports a remaining pool's
  # settings as its own, which would read as a change that replaces it.
  lifecycle {
    ignore_changes = [node_config]
  }

  depends_on = [
    time_sleep.apis,
    google_kms_crypto_key_iam_member.cluster_secrets,
    google_project_iam_member.nodes,
  ]
}

resource "google_container_node_pool" "this" {
  project  = var.project
  name     = "default"
  location = local.cluster_location
  cluster  = google_container_cluster.this.name

  # The autoscaler keeps the pool from shrinking below its minimum but does
  # not grow it there, so the pool starts with that many.
  initial_node_count = local.node_pool_initial_count

  # Counted over the whole cluster, as on AWS, not per zone.
  autoscaling {
    total_min_node_count = var.node_count_min
    total_max_node_count = var.node_count_max
    location_policy      = "BALANCED"
  }

  management {
    auto_repair  = true
    auto_upgrade = true
  }

  upgrade_settings {
    max_surge       = 1
    max_unavailable = 0
  }

  node_config {
    machine_type    = var.node_machine_type
    disk_size_gb    = var.node_disk_gb
    disk_type       = "pd-balanced"
    service_account = google_service_account.nodes.email
    oauth_scopes    = ["https://www.googleapis.com/auth/cloud-platform"]
    labels          = var.labels

    workload_metadata_config {
      mode = "GKE_METADATA"
    }

    shielded_instance_config {
      enable_secure_boot          = true
      enable_integrity_monitoring = true
    }
  }

  # Only the pool's size at creation; changing it would replace the pool.
  lifecycle {
    ignore_changes = [initial_node_count]
  }
}

resource "google_artifact_registry_repository" "images" {
  project       = var.project
  location      = var.region
  repository_id = var.image_repository_name
  format        = "DOCKER"
  labels        = var.labels

  # A tag names one image for good, so a deployed tag cannot change under
  # the cluster. Deploy by digest all the same.
  docker_config {
    immutable_tags = true
  }

  depends_on = [time_sleep.apis]
}
