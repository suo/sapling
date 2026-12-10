# The blob bucket, and the identity the servers use to reach it.

resource "google_storage_bucket" "blobs" {
  project  = var.project
  name     = local.bucket_name
  location = var.region
  labels   = var.labels

  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"
  force_destroy               = var.bucket_force_destroy

  versioning {
    enabled = true
  }

  # What stands behind a deleted version: the servers' identity may delete
  # versions, and nobody can purge a soft-deleted object early.
  soft_delete_policy {
    retention_duration_seconds = var.bucket_soft_delete_retention_days * 86400
  }

  # Blobs are immutable and content-addressed, so a noncurrent version is an
  # overwrite or a deletion to be able to undo, not history to keep. Nothing
  # here deletes a live object: the servers do not expire blobs, and an age
  # rule would delete ones they still count on.
  lifecycle_rule {
    condition {
      days_since_noncurrent_time = var.bucket_noncurrent_version_retention_days
    }

    action {
      type = "Delete"
    }
  }

  lifecycle {
    prevent_destroy = true

    precondition {
      condition     = !can(regex("google|^goog", local.bucket_name))
      error_message = "A bucket name may not contain \"google\" or start with \"goog\": set bucket_name."
    }
  }

  depends_on = [time_sleep.apis]
}

resource "google_service_account" "mononoke" {
  project      = var.project
  account_id   = var.name
  display_name = "Mononoke servers"
}

# Read, write and delete objects of this bucket, noncurrent versions
# included: Cloud Storage has no narrower role that still allows the
# overwrites of mutable blobs. It cannot delete the bucket or change its
# settings.
resource "google_storage_bucket_iam_member" "mononoke" {
  bucket = google_storage_bucket.blobs.name
  role   = "roles/storage.objectUser"
  member = google_service_account.mononoke.member
}

# Workload Identity: pods running as the Kubernetes service account act as
# the Google service account.
resource "google_service_account_iam_member" "workload_identity" {
  service_account_id = google_service_account.mononoke.name
  role               = "roles/iam.workloadIdentityUser"
  member             = "serviceAccount:${var.project}.svc.id.goog[${var.kubernetes_namespace}/${var.kubernetes_service_account}]"

  depends_on = [google_container_cluster.this]
}
