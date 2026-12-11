# Outputs shared with ../aws have the same name and meaning there.

output "cluster_name" {
  description = "Name of the Kubernetes cluster."
  value       = google_container_cluster.this.name
}

output "cluster_endpoint" {
  description = "Address of the Kubernetes API: with control_plane_access dns, the cluster's DNS name."
  value       = local.dns_access ? google_container_cluster.this.control_plane_endpoints_config[0].dns_endpoint_config[0].endpoint : google_container_cluster.this.endpoint
}

output "cluster_dns_endpoint" {
  description = "The DNS name the Kubernetes API is reached by with control_plane_access dns; null otherwise."
  value       = local.dns_access ? google_container_cluster.this.control_plane_endpoints_config[0].dns_endpoint_config[0].endpoint : null
}

output "kubeconfig_command" {
  description = "Command that adds the cluster to the local kubeconfig."
  value       = "gcloud container clusters get-credentials ${google_container_cluster.this.name} --location ${local.cluster_location} --project ${var.project}${local.dns_access ? " --dns-endpoint" : ""}"
}

output "image_repository" {
  description = "Where to push the server image."
  value       = "${var.region}-docker.pkg.dev/${var.project}/${google_artifact_registry_repository.images.repository_id}/mononoke"
}

output "image_registry_login_command" {
  description = "Command that lets podman or docker push to image_repository."
  value       = "gcloud auth print-access-token | podman login -u oauth2accesstoken --password-stdin ${var.region}-docker.pkg.dev"
}

output "database_host" {
  description = "Private address of the database."
  value       = google_sql_database_instance.this.private_ip_address
}

output "database_port" {
  description = "Port of the database."
  value       = 3306
}

output "database_name" {
  description = "The database Mononoke uses."
  value       = google_sql_database.this.name
}

output "database_user" {
  description = "The database user the servers connect as."
  value       = var.database_user
}

output "database_password_secret" {
  description = "The secret in the cloud's secret store that holds the password of database_user."
  value       = google_secret_manager_secret.database_password["database-password"].id
}

output "database_password_command" {
  description = "Command that prints the password of database_user."
  value       = "gcloud secrets versions access latest --secret=${google_secret_manager_secret.database_password["database-password"].secret_id} --project=${var.project}"
}

output "database_admin_user" {
  description = "The database user that owns the schema."
  value       = google_sql_user.admin.name
}

output "database_admin_password_secret" {
  description = "The secret in the cloud's secret store that holds the password of database_admin_user."
  value       = google_secret_manager_secret.database_password["database-admin-password"].id
}

output "database_admin_password_command" {
  description = "Command that prints the password of database_admin_user."
  value       = "gcloud secrets versions access latest --secret=${google_secret_manager_secret.database_password["database-admin-password"].secret_id} --project=${var.project}"
}

output "database_ca_certificate" {
  description = "The CA of the database server's certificate, to verify it with (the chart's database.caSecretName, with tlsMode verify-ca)."
  # A CA certificate is public; the provider marks the whole block sensitive.
  value = nonsensitive(one(google_sql_database_instance.this.server_ca_cert[*].cert))
}

output "bucket_name" {
  description = "Name of the blob bucket."
  value       = google_storage_bucket.blobs.name
}

output "blobstore_url" {
  description = "The bucket as an object store URL."
  value       = "gs://${google_storage_bucket.blobs.name}"
}

output "workload_identity" {
  description = "The cloud identity the servers act as."
  value       = google_service_account.mononoke.email
}

output "hostnames" {
  description = "Host name of each server."
  value       = local.hostnames
}

output "load_balancer_addresses" {
  description = "The reserved address of each host name: private addresses with load_balancer internal."
  value       = local.addresses
}

output "dns_records" {
  description = "The A records the host names need. Made here when dns_zone is set, and with load_balancer internal, in the module's private zone; otherwise create them, or the certificate is never issued."
  value       = { for key, hostname in local.hostnames : hostname => local.addresses[key] }
}

output "psc_nat_subnets" {
  description = "With psc_consumer_projects: the NAT subnet of each server's service attachment, and its range, which connections through that attachment arrive from. Null when nothing is published."
  value = local.published ? {
    for key, subnet in google_compute_subnetwork.psc_nat : key => { name = subnet.name, cidr = subnet.ip_cidr_range }
  } : null
}

output "service_attachments_command" {
  description = "With psc_consumer_projects: command that prints the URI of each server's service attachment, which a consumer connects an endpoint to. The cluster makes the attachments from the chart's objects, so they exist once the chart is installed, and Terraform never knows them. Null when nothing is published."
  value       = local.published ? "kubectl -n ${var.kubernetes_namespace} get serviceattachments.networking.gke.io -o custom-columns=NAME:.metadata.name,URI:.status.serviceAttachmentURL" : null
}

output "certificate" {
  description = "The certificate the load balancer presents; null when the servers end the clients' TLS (load_balancer network and internal), with a certificate you supply."
  value       = local.application_lb ? google_compute_managed_ssl_certificate.this[0].name : null
}

output "database_bookmarks_name" {
  description = "The database of the bookmarks tables."
  value       = local.database_bookmarks_name
}

output "config_storage" {
  description = "The storage section of the input of render_config.py."
  value = {
    object_store = { url = "gs://${google_storage_bucket.blobs.name}" }
    metadata = {
      mysql = {
        host               = google_sql_database_instance.this.private_ip_address
        port               = 3306
        database           = google_sql_database.this.name
        bookmarks_database = local.database_bookmarks_name
        user_file          = "${local.database_secret_dir}/username"
        password_file      = "${local.database_secret_dir}/password"
      }
    }
  }
}

locals {
  # What makes the cluster give a Service an internal load balancer.
  internal_service_annotations = {
    "networking.gke.io/load-balancer-type" = "Internal"
  }

  # The chart's Service of each server, by kind of load balancer: each map
  # is empty unless its kind is the one in use.
  services_application = {
    for key, hostname in local.hostnames : key => {
      type                  = "ClusterIP"
      externalTrafficPolicy = ""
      # The backend configs are objects of values/gke.yaml.
      annotations = {
        "cloud.google.com/neg"            = jsonencode({ ingress = true })
        "cloud.google.com/app-protocols"  = jsonencode({ https = "HTTPS" })
        "cloud.google.com/backend-config" = jsonencode({ default = "mononoke-${local.components[key]}" })
      }
    } if local.application_lb
  }
  services_network = {
    for key, hostname in local.hostnames : key => {
      type = "LoadBalancer"
      # Keeps the client's address, which the servers' limit on failed
      # logins counts by.
      externalTrafficPolicy = "Local"
      annotations = {
        "cloud.google.com/l4-rbs"                      = "enabled"
        "networking.gke.io/load-balancer-ip-addresses" = google_compute_address.service[key].name
      }
    } if var.load_balancer == "network"
  }
  services_internal = {
    for key, hostname in local.hostnames : key => {
      type                  = "LoadBalancer"
      externalTrafficPolicy = "Local"
      annotations           = merge(local.internal_service_annotations, local.published_service_annotations)
      loadBalancerIP        = google_compute_address.internal[key].address
      # The cluster opens its firewall to these ranges only. Connections
      # through a server's service attachment arrive from its NAT subnet.
      loadBalancerSourceRanges = concat(local.internal_client_cidrs, local.published ? [local.psc_nat_cidrs[key]] : [])
    } if local.internal_lb
  }
  service_values = merge(local.services_application, local.services_network, local.services_internal)

  # Published servers: endpoints that consumers open to all regions of
  # their networks need a load balancer that is open to all regions too.
  published_service_annotations = {
    for key, value in {
      "networking.gke.io/internal-load-balancer-allow-global-access" = "true"
    } : key => value if local.published
  }

  # The chart makes a service attachment for each server from these: who
  # may connect, and the NAT subnet of each.
  publish_values = {
    for key in ["publish"] : key => {
      enabled = true
      consumers = [
        for project in sort(keys(var.psc_consumer_projects)) :
        { project = project, connectionLimit = var.psc_consumer_projects[project] }
      ]
      natSubnets = {
        for server, subnet in google_compute_subnetwork.psc_nat : server => [subnet.name]
      }
    } if local.published
  }

  # With internal load balancers the chart is told to refuse whatever would
  # give a server an external address.
  internal_only_values = {
    for key, value in {
      internalOnly = {
        enabled            = true
        serviceAnnotations = local.internal_service_annotations
      }
    } : key => value if local.internal_lb
  }
}

output "helm_values" {
  description = "Values for the Helm chart, to pass after values/gke.yaml (and values/gke-private.yaml with load_balancer internal). With psc_consumer_projects they also tell the chart to publish the servers."
  value = merge(local.internal_only_values, local.publish_values, {
    image = {
      repository = "${var.region}-docker.pkg.dev/${var.project}/${google_artifact_registry_repository.images.repository_id}/mononoke"
    }
    serviceAccount = {
      name = var.kubernetes_service_account
      annotations = {
        "iam.gke.io/gcp-service-account" = google_service_account.mononoke.email
      }
    }
    database = {
      host          = google_sql_database_instance.this.private_ip_address
      port          = 3306
      name          = google_sql_database.this.name
      bookmarksName = local.database_bookmarks_name
      secretName    = var.kubernetes_database_secret
      # Encrypted, server not verified: its certificate names the instance,
      # not the private address. database_ca_certificate is for verify-ca.
      tlsMode = var.database_require_tls ? "required" : "disabled"
    }
    migrations = {
      secretName = var.kubernetes_database_admin_secret
    }
    tls = {
      mode = local.application_lb ? "loadBalancer" : "server"
    }
    networkPolicy = {
      # Who may reach the serving ports. application: Google's front ends
      # and health checkers. network: clients keep their own addresses.
      # internal: they do too, and come from inside the network.
      # Published: also the NAT subnets of the service attachments.
      ingressFrom = [
        for cidr in(local.application_lb ? ["130.211.0.0/22", "35.191.0.0/16"] : local.internal_lb ? concat(local.internal_client_cidrs, local.published ? [for server in ["mononoke", "gitServer", "lfsServer"] : local.psc_nat_cidrs[server]] : []) : ["0.0.0.0/0"]) :
        { ipBlock = { cidr = cidr } }
      ]
      egress = {
        database = [{ ipBlock = { cidr = "${google_sql_database_instance.this.private_ip_address}/32" } }]
      }
    }
    ingress = {
      enabled = local.application_lb
      hosts   = local.hostnames
      annotations = local.application_lb ? {
        "kubernetes.io/ingress.global-static-ip-name" = google_compute_global_address.ingress[0].name
        "ingress.gcp.kubernetes.io/pre-shared-cert"   = google_compute_managed_ssl_certificate.this[0].name
      } : {}
    }
    # Names the objects of values/gke.yaml refer to.
    extraValues = {
      sslPolicy      = local.application_lb ? google_compute_ssl_policy.this[0].name : ""
      securityPolicy = one(google_compute_security_policy.this[*].name) == null ? "" : one(google_compute_security_policy.this[*].name)
    }
    services = {
      for key, hostname in local.hostnames : key => merge(
        key == "lfsServer" ? { publicUrl = "https://${hostname}/" } : {},
        { service = local.service_values[key] },
      )
    }
  })
}
