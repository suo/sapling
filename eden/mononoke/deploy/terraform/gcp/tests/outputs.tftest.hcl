# Checks, with mocked providers, what the module would create and the shape
# of the outputs the chart and render_config.py consume. Nothing is created,
# so nothing here shows that a cloud accepts it.

mock_provider "google" {
  mock_data "google_project" {
    defaults = {
      number = "123456789012"
    }
  }

  mock_resource "google_compute_network" {
    defaults = {
      id = "projects/example-project/global/networks/mononoke"
    }
  }

  mock_resource "google_service_account" {
    defaults = {
      name   = "projects/example-project/serviceAccounts/mononoke@example-project.iam.gserviceaccount.com"
      email  = "mononoke@example-project.iam.gserviceaccount.com"
      member = "serviceAccount:mononoke@example-project.iam.gserviceaccount.com"
    }
  }

  mock_resource "google_sql_database_instance" {
    defaults = {
      private_ip_address = "10.20.0.3"
    }
  }
}
mock_provider "random" {}
mock_provider "time" {}

variables {
  project                        = "example-project"
  region                         = "us-central1"
  domain                         = "scm.example.com"
  control_plane_authorized_cidrs = ["203.0.113.7/32"]
}

run "application_load_balancer" {
  command = apply

  variables {
    dns_zone = "example-zone"
  }

  assert {
    condition     = output.helm_values.tls.mode == "loadBalancer" && output.helm_values.ingress.enabled
    error_message = "An application load balancer ends the clients' TLS at an Ingress."
  }

  assert {
    condition = alltrue([
      for annotation in ["kubernetes.io/ingress.global-static-ip-name", "ingress.gcp.kubernetes.io/pre-shared-cert"] :
      contains(keys(output.helm_values.ingress.annotations), annotation)
    ])
    error_message = "The Ingress needs the reserved address and the certificate."
  }

  assert {
    condition     = sort(keys(output.helm_values.services)) == tolist(["gitServer", "lfsServer", "mononoke"])
    error_message = "Service keys must be the chart's."
  }

  assert {
    condition = alltrue([
      for name, service in output.helm_values.services :
      service.service.type == "ClusterIP" && service.service.annotations["cloud.google.com/app-protocols"] == "{\"https\":\"HTTPS\"}"
    ])
    error_message = "Every server is a TLS backend of the load balancer."
  }

  assert {
    condition     = output.helm_values.services.gitServer.service.annotations["cloud.google.com/backend-config"] == "{\"default\":\"mononoke-git-server\"}"
    error_message = "Each Service names the backend config of values/gke.yaml."
  }

  assert {
    condition     = output.helm_values.services.lfsServer.publicUrl == "https://lfs.scm.example.com/"
    error_message = "The LFS server needs its public URL."
  }

  assert {
    condition     = output.hostnames == { mononoke = "sl.scm.example.com", gitServer = "git.scm.example.com", lfsServer = "lfs.scm.example.com" }
    error_message = "Unexpected host names."
  }

  assert {
    condition     = length(google_dns_record_set.hostnames) == 3 && length(google_compute_address.service) == 0 && length(output.dns_records) == 3
    error_message = "One DNS record per host name, on the one global address."
  }

  assert {
    condition     = output.blobstore_url == "gs://example-project-mononoke-blobs" && output.config_storage.object_store.url == output.blobstore_url
    error_message = "Unexpected bucket URL."
  }

  assert {
    condition     = output.config_storage.metadata.mysql.password_file == "/etc/mononoke/secrets/database/password" && output.helm_values.database.secretName == "mononoke-database"
    error_message = "The config must name the files the chart mounts."
  }

  assert {
    condition     = output.database_user == "mononoke" && output.database_admin_user == "mononoke_admin" && output.helm_values.migrations.secretName == "mononoke-database-admin"
    error_message = "The migration connects as the schema's owner, the servers as another user."
  }

  assert {
    condition     = output.config_storage.metadata.mysql.bookmarks_database == "mononoke_bookmarks" && output.helm_values.database.bookmarksName == "mononoke_bookmarks"
    error_message = "The bookmarks tables need their own database."
  }

  # Data safety.

  assert {
    condition     = google_sql_database.this.deletion_policy == "PREVENT" && google_sql_database.bookmarks.deletion_policy == "PREVENT" && google_sql_user.admin.deletion_policy == "ABANDON"
    error_message = "A destroy must not drop the databases or the admin user: the instance's protection is checked only after they are gone."
  }

  assert {
    condition     = google_sql_database_instance.this.deletion_protection && google_sql_database_instance.this.settings[0].deletion_protection_enabled
    error_message = "The instance must be protected from Terraform and from everyone else."
  }

  assert {
    condition     = google_sql_database_instance.this.settings[0].retain_backups_on_delete && google_sql_database_instance.this.settings[0].final_backup_config[0].enabled && google_sql_database_instance.this.settings[0].final_backup_config[0].retention_days == 30
    error_message = "Backups must outlive the instance, and deleting it must take a final one."
  }

  assert {
    condition     = google_sql_database_instance.this.database_version == "MYSQL_8_4" && google_sql_database_instance.this.settings[0].backup_configuration[0].binary_log_enabled
    error_message = "MySQL 8.4 with binary logs, for point-in-time recovery."
  }

  assert {
    condition     = google_sql_database_instance.this.settings[0].edition == "ENTERPRISE" && google_sql_database_instance.this.settings[0].tier == "db-custom-4-16384"
    error_message = "A db-custom tier needs the edition spelt out: the service's default refuses it."
  }

  assert {
    condition     = !google_sql_database_instance.this.settings[0].ip_configuration[0].ipv4_enabled
    error_message = "The database must have no public address."
  }

  assert {
    condition     = !google_storage_bucket.blobs.force_destroy && google_storage_bucket.blobs.versioning[0].enabled && google_storage_bucket.blobs.soft_delete_policy[0].retention_duration_seconds == 30 * 86400
    error_message = "The bucket keeps versions, keeps deleted objects restorable, and is never emptied by a destroy."
  }

  assert {
    condition = alltrue(flatten([
      for rule in google_storage_bucket.blobs.lifecycle_rule : [
        for condition in rule.condition :
        condition.age == null && length(coalesce(condition.matches_prefix, [])) == 0 && condition.days_since_noncurrent_time == 30
      ]
    ])) && length(google_storage_bucket.blobs.lifecycle_rule) == 1
    error_message = "No lifecycle rule may delete a live object: the servers do not expire blobs."
  }

  assert {
    condition     = google_container_cluster.this.deletion_protection
    error_message = "The cluster is protected by default."
  }

  # Passwords stay out of the state.

  assert {
    condition     = google_sql_user.admin.password == null && google_sql_user.admin.password_wo_version == 1
    error_message = "The admin password must be a write-only argument."
  }

  assert {
    condition     = google_secret_manager_secret_version.database_password.secret_data == null && google_secret_manager_secret_version.database_admin_password.secret_data == null
    error_message = "The secret versions must take their data through the write-only argument."
  }

  # Access.

  assert {
    condition     = google_service_account_iam_member.workload_identity.member == "serviceAccount:example-project.svc.id.goog[mononoke/mononoke]"
    error_message = "Workload Identity must bind the chart's service account."
  }

  assert {
    condition     = !contains(keys(google_project_iam_member.nodes), "roles/artifactregistry.reader") && google_artifact_registry_repository_iam_member.nodes.role == "roles/artifactregistry.reader"
    error_message = "Nodes read images of the one repository, not of the project."
  }

  assert {
    condition     = google_container_cluster.this.master_authorized_networks_config[0].gcp_public_cidrs_access_enabled == false && google_container_cluster.this.database_encryption[0].state == "ENCRYPTED"
    error_message = "The control plane admits the given ranges only, and Secrets are encrypted with the module's key."
  }

  assert {
    condition     = !google_container_cluster.this.private_cluster_config[0].enable_private_endpoint && [for block in google_container_cluster.this.master_authorized_networks_config[0].cidr_blocks : block.cidr_block] == ["203.0.113.7/32"] && length(google_container_cluster.this.control_plane_endpoints_config) == 0
    error_message = "By default the Kubernetes API is reached at its public address, from the given ranges."
  }

  assert {
    condition     = output.cluster_dns_endpoint == null && !strcontains(output.kubeconfig_command, "--dns-endpoint") && output.cluster_endpoint == google_container_cluster.this.endpoint
    error_message = "By default the outputs name the API's address."
  }

  assert {
    condition     = !google_container_cluster.this.master_auth[0].client_certificate_config[0].issue_client_certificate
    error_message = "The cluster issues no client certificate."
  }

  assert {
    condition     = length(google_compute_router.this) == 1 && length(google_compute_router_nat.this) == 1 && google_compute_subnetwork.nodes.private_ip_google_access
    error_message = "By default nodes reach the internet through NAT, and Google's APIs without it."
  }

  assert {
    condition     = google_container_cluster.this.logging_config[0].enable_components == tolist(["SYSTEM_COMPONENTS", "WORKLOADS"]) && google_container_cluster.this.monitoring_config[0].enable_components == tolist(["SYSTEM_COMPONENTS"])
    error_message = "By default the cluster logs its system components and the workloads, and monitors the former."
  }

  assert {
    condition     = contains(local.apis, "cloudresourcemanager.googleapis.com") && contains(local.apis, "iamcredentials.googleapis.com")
    error_message = "The module must enable the APIs its resources and Workload Identity use."
  }

  assert {
    condition     = google_container_node_pool.this.autoscaling[0].total_min_node_count == 3 && google_container_cluster.this.location == "us-central1"
    error_message = "Node counts are totals, and the cluster is regional unless a zone is given."
  }

  assert {
    condition     = google_container_node_pool.this.initial_node_count == 1 && length(google_sql_database_instance.this.settings[0].location_preference) == 0
    error_message = "A regional cluster starts with its minimum spread over three zones, and the database's zone is left to Cloud SQL."
  }

  assert {
    condition     = output.helm_values.networkPolicy.ingressFrom == [{ ipBlock = { cidr = "130.211.0.0/22" } }, { ipBlock = { cidr = "35.191.0.0/16" } }] && output.helm_values.networkPolicy.egress.database == [{ ipBlock = { cidr = "10.20.0.3/32" } }]
    error_message = "Only the load balancer reaches the serving ports, and the servers reach the database."
  }

  assert {
    condition = output.helm_values.extraValues.securityPolicy == "mononoke" && output.helm_values.extraValues.sslPolicy == "mononoke" && anytrue([
      for rule in google_compute_security_policy.this[0].rule :
      rule.action == "throttle" && rule.rate_limit_options[0].rate_limit_threshold[0].count == 3000
    ])
    error_message = "Behind the application load balancer, requests are limited there."
  }

  assert {
    condition     = jsonencode(output.helm_values) == jsonencode(jsondecode(file("${path.module}/../../chart/mononoke/values/example-terraform-gke.json")))
    error_message = "The chart's example values must be what this module outputs: regenerate chart/mononoke/values/example-terraform-gke.json."
  }
}

# Unprotecting the cluster must leave the data protected.
# A new admin password does not touch the servers' password, and an
# instance restored under another name can be adopted.
run "admin_password_and_instance_name" {
  command = apply

  variables {
    database_admin_password_version = 2
    database_instance_name          = "mononoke-restored"
  }

  assert {
    condition     = google_sql_user.admin.password_wo_version == 2 && google_secret_manager_secret_version.database_admin_password.secret_data_wo_version == 2 && google_secret_manager_secret_version.database_password.secret_data_wo_version == 1
    error_message = "The admin password has its own version."
  }

  assert {
    condition     = google_sql_database_instance.this.name == "mononoke-restored" && google_sql_database.this.instance == "mononoke-restored"
    error_message = "The instance takes the name it is given."
  }
}

run "cluster_unprotected" {
  command = apply

  variables {
    cluster_deletion_protection = false
  }

  assert {
    condition     = !google_container_cluster.this.deletion_protection
    error_message = "The cluster's protection follows its variable."
  }

  assert {
    condition     = google_sql_database_instance.this.deletion_protection && google_sql_database_instance.this.settings[0].deletion_protection_enabled && google_sql_database.this.deletion_policy == "PREVENT"
    error_message = "The database must stay protected when the cluster is not."
  }

  assert {
    condition     = !google_storage_bucket.blobs.force_destroy
    error_message = "The bucket must stay protected when the cluster is not."
  }
}

run "network_load_balancers" {
  command = apply

  variables {
    load_balancer = "network"
  }

  assert {
    condition     = output.helm_values.tls.mode == "server" && !output.helm_values.ingress.enabled && output.certificate == null
    error_message = "With passthrough load balancers the servers end the clients' TLS."
  }

  assert {
    condition = alltrue([
      for name, service in output.helm_values.services :
      service.service.type == "LoadBalancer" && service.service.externalTrafficPolicy == "Local" && !contains(keys(service.service.annotations), "cloud.google.com/backend-config")
    ])
    error_message = "Each server gets its own load balancer, which keeps client addresses and carries nothing of the Ingress."
  }

  assert {
    condition     = length(google_compute_address.service) == 3 && length(google_dns_record_set.hostnames) == 0
    error_message = "One reserved address per server; no records without a zone."
  }

  assert {
    condition     = length(google_compute_security_policy.this) == 0 && output.helm_values.extraValues.securityPolicy == ""
    error_message = "No request limit where there is no application load balancer."
  }

  assert {
    condition     = jsonencode(output.helm_values) == jsonencode(jsondecode(file("${path.module}/../../chart/mononoke/values/example-terraform-gke-network.json")))
    error_message = "The chart's example values must be what this module outputs: regenerate chart/mononoke/values/example-terraform-gke-network.json."
  }
}

# Servers reached from inside the network only: nothing the module makes for
# them has an external address.
run "internal_load_balancers" {
  command = apply

  variables {
    load_balancer = "internal"
  }

  override_resource {
    target = google_compute_address.internal["mononoke"]
    values = {
      address = "10.10.0.10"
    }
  }

  override_resource {
    target = google_compute_address.internal["gitServer"]
    values = {
      address = "10.10.0.11"
    }
  }

  override_resource {
    target = google_compute_address.internal["lfsServer"]
    values = {
      address = "10.10.0.12"
    }
  }

  assert {
    condition     = length(google_compute_global_address.ingress) == 0 && length(google_compute_address.service) == 0
    error_message = "No external address, global or regional."
  }

  assert {
    condition     = google_compute_global_address.service_networking.address_type == "INTERNAL" && google_compute_global_address.service_networking.purpose == "VPC_PEERING"
    error_message = "The one global address left is the private range of the database's peering."
  }

  assert {
    condition     = length(google_compute_managed_ssl_certificate.this) == 0 && length(google_compute_ssl_policy.this) == 0 && length(google_compute_security_policy.this) == 0
    error_message = "No managed certificate, TLS policy or security policy: those belong to the application load balancer."
  }

  assert {
    condition = length(google_compute_address.internal) == 3 && alltrue([
      for address in google_compute_address.internal :
      address.address_type == "INTERNAL" && address.subnetwork == google_compute_subnetwork.nodes.id
    ])
    error_message = "One reserved private address of the node subnet per server."
  }

  assert {
    condition     = length(google_dns_record_set.hostnames) == 0 && length(google_dns_record_set.private) == 3
    error_message = "The host names are in the private zone and in no other."
  }

  assert {
    condition     = google_dns_managed_zone.private[0].visibility == "private" && google_dns_managed_zone.private[0].dns_name == "scm.example.com." && [for network in google_dns_managed_zone.private[0].private_visibility_config[0].networks : network.network_url] == [google_compute_network.this.id]
    error_message = "The zone of the domain is private, and visible to this network only."
  }

  assert {
    condition     = output.dns_records == { "sl.scm.example.com" = "10.10.0.10", "git.scm.example.com" = "10.10.0.11", "lfs.scm.example.com" = "10.10.0.12" } && alltrue([for name, record in google_dns_record_set.private : record.rrdatas == tolist([output.load_balancer_addresses[name]])])
    error_message = "Each host name resolves to its server's private address."
  }

  assert {
    condition     = output.helm_values.tls.mode == "server" && !output.helm_values.ingress.enabled && output.certificate == null && output.helm_values.extraValues.securityPolicy == ""
    error_message = "The servers end the clients' TLS; there is no Ingress and no request limit at a load balancer."
  }

  assert {
    condition = alltrue([
      for name, service in output.helm_values.services :
      service.service.type == "LoadBalancer" && service.service.externalTrafficPolicy == "Local" && service.service.annotations == { "networking.gke.io/load-balancer-type" = "Internal" } && service.service.loadBalancerIP == output.load_balancer_addresses[name]
    ])
    error_message = "Each server gets an internal load balancer on its reserved address, which keeps client addresses."
  }

  assert {
    condition     = output.helm_values.internalOnly.enabled && output.helm_values.internalOnly.serviceAnnotations == { "networking.gke.io/load-balancer-type" = "Internal" }
    error_message = "The chart is told to refuse a Service that would get an external load balancer."
  }

  assert {
    condition = output.helm_values.networkPolicy.ingressFrom == [{ ipBlock = { cidr = "10.10.0.0/20" } }, { ipBlock = { cidr = "10.12.0.0/16" } }] && alltrue([
      for name, service in output.helm_values.services : service.service.loadBalancerSourceRanges == tolist(["10.10.0.0/20", "10.12.0.0/16"])
    ])
    error_message = "Only the node and pod ranges reach the serving ports."
  }

  assert {
    condition     = google_container_cluster.this.enable_l4_ilb_subsetting
    error_message = "Internal load balancers send to the nodes that run a server."
  }

  assert {
    condition     = length(google_compute_subnetwork.psc_nat) == 0 && !can(output.helm_values.publish) && output.psc_nat_subnets == null && output.service_attachments_command == null
    error_message = "Without consumer projects nothing is published: no NAT subnet, and nothing about publishing in the chart's values or the outputs."
  }

  assert {
    condition     = jsonencode(output.helm_values) == jsonencode(jsondecode(file("${path.module}/../../chart/mononoke/values/example-terraform-gke-private.json")))
    error_message = "The chart's example values must be what this module outputs: regenerate chart/mononoke/values/example-terraform-gke-private.json."
  }
}

# The servers published to networks that have no route to this one.
run "published" {
  command = apply

  variables {
    load_balancer = "internal"
    psc_consumer_projects = {
      "consumer-project-a" = 4
      "consumer-project-b" = 2
    }
  }

  override_resource {
    target = google_compute_address.internal["mononoke"]
    values = {
      address = "10.10.0.10"
    }
  }

  override_resource {
    target = google_compute_address.internal["gitServer"]
    values = {
      address = "10.10.0.11"
    }
  }

  override_resource {
    target = google_compute_address.internal["lfsServer"]
    values = {
      address = "10.10.0.12"
    }
  }

  assert {
    condition = length(google_compute_subnetwork.psc_nat) == 3 && alltrue([
      for subnet in google_compute_subnetwork.psc_nat :
      subnet.purpose == "PRIVATE_SERVICE_CONNECT" && subnet.network == google_compute_network.this.id && subnet.region == "us-central1"
    ])
    error_message = "One NAT subnet per server, of the purpose service attachments take, in the servers' network and region."
  }

  assert {
    condition     = { for key, subnet in google_compute_subnetwork.psc_nat : key => subnet.ip_cidr_range } == { mononoke = "10.14.0.0/24", gitServer = "10.14.1.0/24", lfsServer = "10.14.2.0/24" }
    error_message = "The NAT subnets are the first three quarters of psc_nat_cidr."
  }

  assert {
    condition     = length(distinct([for subnet in google_compute_subnetwork.psc_nat : subnet.name])) == 3 && output.psc_nat_subnets.gitServer == { name = "mononoke-psc-git-server", cidr = "10.14.1.0/24" }
    error_message = "Each server has a NAT subnet of its own: a NAT subnet serves one service attachment."
  }

  assert {
    condition     = output.helm_values.publish.enabled && output.helm_values.publish.consumers == [{ project = "consumer-project-a", connectionLimit = 4 }, { project = "consumer-project-b", connectionLimit = 2 }]
    error_message = "The chart is given the projects that may connect, each with its limit."
  }

  assert {
    condition     = output.helm_values.publish.natSubnets == { mononoke = ["mononoke-psc-mononoke"], gitServer = ["mononoke-psc-git-server"], lfsServer = ["mononoke-psc-lfs-server"] }
    error_message = "The chart is given each server's NAT subnet by name."
  }

  assert {
    condition = alltrue([
      for name, service in output.helm_values.services :
      service.service.annotations == { "networking.gke.io/load-balancer-type" = "Internal", "networking.gke.io/internal-load-balancer-allow-global-access" = "true" } && service.service.type == "LoadBalancer" && service.service.externalTrafficPolicy == "Local"
    ])
    error_message = "A published load balancer is internal, and open to all regions, as consumers' endpoints may be."
  }

  assert {
    condition = alltrue([
      for name, service in output.helm_values.services :
      service.service.loadBalancerSourceRanges == tolist(["10.10.0.0/20", "10.12.0.0/16", google_compute_subnetwork.psc_nat[name].ip_cidr_range])
    ])
    error_message = "Each load balancer admits the node and pod ranges and its own NAT subnet, which connections through its attachment arrive from."
  }

  assert {
    condition     = output.helm_values.networkPolicy.ingressFrom == [for cidr in ["10.10.0.0/20", "10.12.0.0/16", "10.14.0.0/24", "10.14.1.0/24", "10.14.2.0/24"] : { ipBlock = { cidr = cidr } }]
    error_message = "The chart's network policy admits the NAT subnets beside the node and pod ranges, and nothing else."
  }

  assert {
    condition     = output.helm_values.internalOnly.enabled && !output.helm_values.ingress.enabled && output.helm_values.tls.mode == "server"
    error_message = "Publishing changes nothing else of the private mode."
  }

  assert {
    condition     = length(google_compute_global_address.ingress) == 0 && length(google_compute_address.service) == 0 && alltrue([for address in google_compute_address.internal : address.address_type == "INTERNAL"])
    error_message = "Publishing creates no external address."
  }

  assert {
    condition     = strcontains(output.service_attachments_command, "kubectl -n mononoke get serviceattachments.networking.gke.io") && strcontains(output.service_attachments_command, ".status.serviceAttachmentURL")
    error_message = "The attachments are made by the cluster: the output is the command that reads their URIs from it."
  }

  assert {
    condition     = jsonencode(output.helm_values) == jsonencode(jsondecode(file("${path.module}/../../chart/mononoke/values/example-terraform-gke-private-published.json")))
    error_message = "The chart's example values must be what this module outputs: regenerate chart/mononoke/values/example-terraform-gke-private-published.json."
  }
}

# Publishing with clients in other subnets as well, and another NAT range.
run "published_other_ranges" {
  command = apply

  variables {
    load_balancer         = "internal"
    internal_client_cidrs = ["10.50.0.0/16"]
    psc_nat_cidr          = "192.168.8.0/26"
    psc_consumer_projects = { "123456789012" = 12 }
  }

  assert {
    condition     = output.helm_values.services.lfsServer.service.loadBalancerSourceRanges == tolist(["10.10.0.0/20", "10.12.0.0/16", "10.50.0.0/16", "192.168.8.32/28"]) && output.helm_values.publish.consumers == [{ project = "123456789012", connectionLimit = 12 }]
    error_message = "The NAT subnets follow psc_nat_cidr, and a project may be named by number."
  }
}

# A service attachment publishes an internal load balancer and no other.
run "publishing_needs_internal_load_balancers" {
  command = plan

  variables {
    load_balancer         = "network"
    psc_consumer_projects = { "consumer-project-a" = 4 }
  }

  expect_failures = [var.psc_consumer_projects]
}

run "publishing_needs_a_limit" {
  command = plan

  variables {
    load_balancer         = "internal"
    psc_consumer_projects = { "consumer-project-a" = 0 }
  }

  expect_failures = [var.psc_consumer_projects]
}

# Every endpoint takes an address of its server's NAT subnet.
run "publishing_needs_room_for_its_limits" {
  command = plan

  variables {
    load_balancer         = "internal"
    psc_nat_cidr          = "192.168.8.0/26"
    psc_consumer_projects = { "consumer-project-a" = 8, "consumer-project-b" = 5 }
  }

  expect_failures = [google_compute_subnetwork.psc_nat]
}

run "nat_range_too_small_to_split" {
  command = plan

  variables {
    load_balancer         = "internal"
    psc_nat_cidr          = "192.168.8.0/28"
    psc_consumer_projects = { "consumer-project-a" = 1 }
  }

  expect_failures = [var.psc_nat_cidr]
}

# Clients in other subnets, or in networks connected to this one.
run "internal_clients_elsewhere" {
  command = apply

  variables {
    load_balancer         = "internal"
    internal_client_cidrs = ["10.50.0.0/16"]
  }

  assert {
    condition     = output.helm_values.networkPolicy.ingressFrom == [{ ipBlock = { cidr = "10.10.0.0/20" } }, { ipBlock = { cidr = "10.12.0.0/16" } }, { ipBlock = { cidr = "10.50.0.0/16" } }] && output.helm_values.services.gitServer.service.loadBalancerSourceRanges == tolist(["10.10.0.0/20", "10.12.0.0/16", "10.50.0.0/16"])
    error_message = "The ranges given are admitted beside the node and pod ranges."
  }
}

# The module's private zone is the only place for the names.
run "internal_refuses_another_zone" {
  command = plan

  variables {
    load_balancer = "internal"
    dns_zone      = "example-zone"
  }

  expect_failures = [var.dns_zone]
}

# The Kubernetes API by its DNS name: no public address, and nothing to
# list where operators come from.
run "dns_control_plane" {
  command = apply

  variables {
    control_plane_access           = "dns"
    control_plane_authorized_cidrs = []
  }

  assert {
    condition     = google_container_cluster.this.private_cluster_config[0].enable_private_nodes && google_container_cluster.this.private_cluster_config[0].enable_private_endpoint
    error_message = "Neither the nodes nor the API have a public address."
  }

  assert {
    condition     = google_container_cluster.this.master_authorized_networks_config[0].private_endpoint_enforcement_enabled && google_container_cluster.this.master_authorized_networks_config[0].gcp_public_cidrs_access_enabled == false
    error_message = "The authorized networks are enforced on the API's private address."
  }

  assert {
    condition     = toset([for block in google_container_cluster.this.master_authorized_networks_config[0].cidr_blocks : block.cidr_block]) == toset(["10.10.0.0/20", "10.12.0.0/16"])
    error_message = "The private address admits the node and pod ranges and nothing else."
  }

  assert {
    condition     = google_container_cluster.this.control_plane_endpoints_config[0].dns_endpoint_config[0].allow_external_traffic && google_container_cluster.this.control_plane_endpoints_config[0].dns_endpoint_config[0].enable_k8s_certs_via_dns == false && google_container_cluster.this.control_plane_endpoints_config[0].dns_endpoint_config[0].enable_k8s_tokens_via_dns == false
    error_message = "The DNS name is reachable from anywhere, by IAM identities only: no client certificates, no service account tokens."
  }

  assert {
    condition     = !google_container_cluster.this.master_auth[0].client_certificate_config[0].issue_client_certificate
    error_message = "The cluster issues no client certificate."
  }

  # The mocked provider names the endpoint only of a cluster it creates:
  # examples/private.assert has the name.
  assert {
    condition     = output.cluster_endpoint == output.cluster_dns_endpoint && endswith(output.kubeconfig_command, " --dns-endpoint")
    error_message = "The outputs name the DNS endpoint, and the kubeconfig uses it."
  }
}

run "dns_control_plane_with_private_ranges" {
  command = apply

  variables {
    control_plane_access           = "dns"
    control_plane_authorized_cidrs = ["10.50.0.0/24"]
  }

  assert {
    condition     = toset([for block in google_container_cluster.this.master_authorized_networks_config[0].cidr_blocks : block.cidr_block]) == toset(["10.10.0.0/20", "10.12.0.0/16", "10.50.0.0/24"])
    error_message = "Ranges given with dns access are admitted to the private address, beside the nodes and pods."
  }
}

# Without the DNS name, a cluster that admits no address is out of reach.
run "authorized_networks_need_a_range" {
  command = plan

  variables {
    control_plane_authorized_cidrs = []
  }

  expect_failures = [var.control_plane_authorized_cidrs]
}

run "without_nat" {
  command = apply

  variables {
    enable_nat = false
  }

  assert {
    condition     = length(google_compute_router.this) == 0 && length(google_compute_router_nat.this) == 0
    error_message = "No router and no NAT gateway."
  }

  assert {
    condition     = google_compute_subnetwork.nodes.private_ip_google_access
    error_message = "Without NAT the nodes still need Google's APIs."
  }
}

run "cluster_telemetry" {
  command = apply

  variables {
    cluster_logging_components    = ["SYSTEM_COMPONENTS"]
    cluster_monitoring_components = ["SYSTEM_COMPONENTS", "POD", "DEPLOYMENT"]
  }

  assert {
    condition     = google_container_cluster.this.logging_config[0].enable_components == tolist(["SYSTEM_COMPONENTS"]) && google_container_cluster.this.monitoring_config[0].enable_components == tolist(["SYSTEM_COMPONENTS", "POD", "DEPLOYMENT"]) && google_container_cluster.this.monitoring_config[0].managed_prometheus[0].enabled
    error_message = "What the cluster logs and monitors follows its variables; managed Prometheus stays on."
  }
}

# The shape for a first evaluation: one zone, no standby.
run "small" {
  command = apply

  variables {
    cluster_zone               = "us-central1-a"
    node_machine_type          = "e2-standard-2"
    node_count_min             = 2
    node_count_max             = 3
    database_tier              = "db-custom-2-8192"
    database_high_availability = false
    database_storage_gb        = 20
  }

  assert {
    condition     = google_container_cluster.this.location == "us-central1-a" && google_container_node_pool.this.location == "us-central1-a"
    error_message = "A zone makes the cluster zonal."
  }

  assert {
    condition     = google_sql_database_instance.this.settings[0].availability_type == "ZONAL" && google_sql_database_instance.this.settings[0].deletion_protection_enabled
    error_message = "A small database is still a protected one."
  }

  assert {
    condition     = local.node_pool_initial_count == 2
    error_message = "A zonal pool starts with the minimum number of nodes. (The pool of an earlier run keeps its size.)"
  }

  assert {
    condition     = google_sql_database_instance.this.settings[0].location_preference[0].zone == "us-central1-a"
    error_message = "The database runs in the zonal cluster's zone unless told otherwise."
  }
}

run "database_zone_elsewhere" {
  command = plan

  variables {
    cluster_zone  = "us-central1-a"
    database_zone = "us-central1-b"
  }

  assert {
    condition     = google_sql_database_instance.this.settings[0].location_preference[0].zone == "us-central1-b"
    error_message = "database_zone overrides the cluster's zone."
  }
}

run "database_zone_outside_the_region" {
  command = plan

  variables {
    database_zone = "europe-west1-b"
  }

  expect_failures = [google_sql_database_instance.this]
}
