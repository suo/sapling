# Addresses, certificate and DNS records for the three host names.
#
# application: one global address for the HTTPS load balancer that the GKE
# Ingress controller creates, and a Google-managed certificate it presents.
# network: one regional address per server for passthrough load balancers;
# the servers present their own certificate, which this module does not make.
# internal: as network, with private addresses of the node subnet and a DNS
# zone that only this network sees. Nothing has an external address.

resource "google_compute_global_address" "ingress" {
  count = local.application_lb ? 1 : 0

  project = var.project
  name    = var.name
}

resource "google_compute_managed_ssl_certificate" "this" {
  count = local.application_lb ? 1 : 0

  project = var.project
  name    = var.name

  managed {
    domains = values(local.hostnames)
  }
}

# What the load balancer accepts from clients: TLS 1.2 or later.
resource "google_compute_ssl_policy" "this" {
  count = local.application_lb ? 1 : 0

  project         = var.project
  name            = var.name
  profile         = "MODERN"
  min_tls_version = "TLS_1_2"
}

# Behind this load balancer every request reaches the servers from Google's
# front ends, so the servers cannot limit failed logins by address. This
# limits requests by client address instead.
resource "google_compute_security_policy" "this" {
  count = local.application_lb && var.load_balancer_rate_limit > 0 ? 1 : 0

  project = var.project
  name    = var.name

  rule {
    description = "At most load_balancer_rate_limit requests a minute from one address."
    action      = "throttle"
    priority    = 1000

    match {
      versioned_expr = "SRC_IPS_V1"

      config {
        src_ip_ranges = ["*"]
      }
    }

    rate_limit_options {
      conform_action = "allow"
      exceed_action  = "deny(429)"
      enforce_on_key = "IP"

      rate_limit_threshold {
        count        = var.load_balancer_rate_limit
        interval_sec = 60
      }
    }
  }

  rule {
    description = "Everything else."
    action      = "allow"
    priority    = 2147483647

    match {
      versioned_expr = "SRC_IPS_V1"

      config {
        src_ip_ranges = ["*"]
      }
    }
  }
}

resource "google_compute_address" "service" {
  for_each = var.load_balancer == "network" ? local.hostnames : {}

  project = var.project
  name    = "${var.name}-${lower(each.key)}"
  region  = var.region
}

# Reserved here, so that the addresses are known before the chart makes the
# load balancers that take them.
resource "google_compute_address" "internal" {
  for_each = local.internal_lb ? local.hostnames : {}

  project      = var.project
  name         = "${var.name}-${lower(each.key)}-internal"
  region       = var.region
  subnetwork   = google_compute_subnetwork.nodes.id
  address_type = "INTERNAL"
  purpose      = "GCE_ENDPOINT"
}

locals {
  addresses = {
    for key, hostname in local.hostnames :
    key => (
      local.application_lb ? google_compute_global_address.ingress[0].address :
      local.internal_lb ? google_compute_address.internal[key].address :
      google_compute_address.service[key].address
    )
  }
}

resource "google_dns_record_set" "hostnames" {
  for_each = var.dns_zone == null || local.internal_lb ? {} : local.hostnames

  project      = var.project
  managed_zone = var.dns_zone
  name         = "${each.value}."
  type         = "A"
  ttl          = 300
  rrdatas      = [local.addresses[each.key]]
}

# internal: the host names resolve in this network only. The zone answers
# for the whole domain there, so the domain must be the deployment's own.
resource "google_dns_managed_zone" "private" {
  count = local.internal_lb ? 1 : 0

  project     = var.project
  name        = var.name
  dns_name    = "${var.domain}."
  description = "Host names of the ${var.name} servers, for this network only."
  visibility  = "private"
  labels      = var.labels

  private_visibility_config {
    networks {
      network_url = google_compute_network.this.id
    }
  }

  depends_on = [time_sleep.apis]
}

resource "google_dns_record_set" "private" {
  for_each = local.internal_lb ? local.hostnames : {}

  project      = var.project
  managed_zone = google_dns_managed_zone.private[0].name
  name         = "${each.value}."
  type         = "A"
  ttl          = 300
  rrdatas      = [google_compute_address.internal[each.key].address]
}
