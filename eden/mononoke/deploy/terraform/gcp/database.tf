# Cloud SQL for MySQL, reachable only on a private address, with backups and
# binary logs for point-in-time recovery.

# One password for the user that owns the schema, one for the servers' user.
# Ephemeral: generated in memory on each run and written only when the
# password's version variable changes, so no state file ever holds them.
locals {
  database_zone = var.database_zone != null ? var.database_zone : var.cluster_zone
}

ephemeral "random_password" "database_admin" {
  length  = 32
  special = false
}

ephemeral "random_password" "database" {
  length  = 32
  special = false
}

resource "google_sql_database_instance" "this" {
  project          = var.project
  name             = coalesce(var.database_instance_name, var.name)
  region           = var.region
  database_version = "MYSQL_${replace(var.database_version, ".", "_")}"
  # Stops Terraform; deletion_protection_enabled below stops everyone.
  deletion_protection = var.database_deletion_protection

  settings {
    tier              = var.database_tier
    edition           = var.database_edition
    availability_type = var.database_high_availability ? "REGIONAL" : "ZONAL"
    disk_type         = "PD_SSD"
    disk_size         = var.database_storage_gb
    disk_autoresize   = true
    user_labels       = var.labels

    # Beside a zonal cluster by default: every query crosses zones otherwise.
    dynamic "location_preference" {
      for_each = local.database_zone == null ? [] : [local.database_zone]

      content {
        zone = location_preference.value
      }
    }

    # Deleting an instance deletes its backups with it unless told otherwise.
    deletion_protection_enabled = var.database_deletion_protection
    retain_backups_on_delete    = true

    final_backup_config {
      enabled        = true
      retention_days = var.database_final_backup_retention_days
    }

    ip_configuration {
      ipv4_enabled    = false
      private_network = google_compute_network.this.id
      ssl_mode        = var.database_require_tls ? "ENCRYPTED_ONLY" : "ALLOW_UNENCRYPTED_AND_ENCRYPTED"
    }

    backup_configuration {
      enabled                        = true
      binary_log_enabled             = true
      start_time                     = "03:00"
      transaction_log_retention_days = min(var.database_backup_retention_days, 7)

      backup_retention_settings {
        retained_backups = var.database_backup_retention_days
        retention_unit   = "COUNT"
      }
    }

    maintenance_window {
      day          = 7
      hour         = 4
      update_track = "stable"
    }

    insights_config {
      query_insights_enabled = true
    }

    database_flags {
      name  = "max_connections"
      value = var.database_max_connections
    }
  }

  # A destroy, or a change that would replace the instance, fails when it is
  # planned, before anything else is touched.
  lifecycle {
    prevent_destroy = true

    precondition {
      condition     = local.database_zone == null || startswith(coalesce(local.database_zone, "-"), "${var.region}-")
      error_message = "database_zone must be a zone of the region."
    }
  }

  depends_on = [google_service_networking_connection.this]
}

# Terraform destroys these before the instance, whose own protection is only
# looked at afterwards: each needs its own. PREVENT makes the provider
# refuse, should a destroy ever get past prevent_destroy.
resource "google_sql_database" "this" {
  project         = var.project
  instance        = google_sql_database_instance.this.name
  name            = var.database_name
  charset         = "utf8mb4"
  collation       = "utf8mb4_0900_bin"
  deletion_policy = var.database_deletion_protection ? "PREVENT" : "DELETE"

  lifecycle {
    prevent_destroy = true
  }
}

resource "google_sql_database" "bookmarks" {
  project         = var.project
  instance        = google_sql_database_instance.this.name
  name            = local.database_bookmarks_name
  charset         = "utf8mb4"
  collation       = "utf8mb4_0900_bin"
  deletion_policy = var.database_deletion_protection ? "PREVENT" : "DELETE"

  lifecycle {
    prevent_destroy = true
  }
}

# The user that owns the schema. The servers' user is not made here: a user
# made through the API may do anything, and the schema migration makes one
# that may only read and write rows. This one may connect from any host
# with every right: the instance has only a private address.
resource "google_sql_user" "admin" {
  project             = var.project
  instance            = google_sql_database_instance.this.name
  name                = var.database_admin_user
  host                = "%"
  password_wo         = ephemeral.random_password.database_admin.result
  password_wo_version = var.database_admin_password_version
  deletion_policy     = var.database_deletion_protection ? "ABANDON" : "DELETE"
}

# The passwords, for whoever creates the Kubernetes Secrets from them.
resource "google_secret_manager_secret" "database_password" {
  for_each = toset(["database-admin-password", "database-password"])

  project   = var.project
  secret_id = "${var.name}-${each.key}"
  labels    = var.labels

  replication {
    auto {}
  }

  depends_on = [time_sleep.apis]
}

resource "google_secret_manager_secret_version" "database_admin_password" {
  secret                 = google_secret_manager_secret.database_password["database-admin-password"].id
  secret_data_wo         = ephemeral.random_password.database_admin.result
  secret_data_wo_version = var.database_admin_password_version

  # The same run sets the password of the user.
  depends_on = [google_sql_user.admin]
}

resource "google_secret_manager_secret_version" "database_password" {
  secret                 = google_secret_manager_secret.database_password["database-password"].id
  secret_data_wo         = ephemeral.random_password.database.result
  secret_data_wo_version = var.database_password_version
}
