# Checks, with mocked providers, what the module would create and the shape
# of the outputs the chart and render_config.py consume. Nothing is created,
# so nothing here shows that a cloud accepts it. The IAM policy documents
# are mocked out entirely.

mock_provider "aws" {
  mock_data "aws_availability_zones" {
    defaults = {
      names = ["us-east-1a", "us-east-1b", "us-east-1c", "us-east-1d"]
    }
  }

  mock_data "aws_caller_identity" {
    defaults = {
      account_id = "123456789012"
    }
  }

  mock_data "aws_partition" {
    defaults = {
      partition = "aws"
    }
  }

  mock_data "aws_iam_policy_document" {
    defaults = {
      json = "{\"Version\":\"2012-10-17\",\"Statement\":[]}"
    }
  }

  mock_resource "aws_eks_cluster" {
    defaults = {
      identity = [{ oidc = [{ issuer = "https://oidc.eks.us-east-1.amazonaws.com/id/EXAMPLE" }] }]
    }
  }

  mock_resource "aws_iam_openid_connect_provider" {
    defaults = {
      arn = "arn:aws:iam::123456789012:oidc-provider/oidc.eks.us-east-1.amazonaws.com/id/EXAMPLE"
    }
  }

  mock_resource "aws_iam_role" {
    defaults = {
      arn = "arn:aws:iam::123456789012:role/mononoke"
    }
  }

  mock_resource "aws_db_instance" {
    defaults = {
      address = "mononoke.example.us-east-1.rds.amazonaws.com"
      port    = 3306
    }
  }

  mock_resource "aws_ecr_repository" {
    defaults = {
      repository_url = "123456789012.dkr.ecr.us-east-1.amazonaws.com/mononoke"
    }
  }

  mock_resource "aws_wafv2_web_acl" {
    defaults = {
      arn = "arn:aws:wafv2:us-east-1:123456789012:regional/webacl/mononoke/00000000-0000-0000-0000-000000000000"
    }
  }

  mock_resource "aws_acm_certificate" {
    defaults = {
      arn = "arn:aws:acm:us-east-1:123456789012:certificate/00000000-0000-0000-0000-000000000000"
      domain_validation_options = [
        { domain_name = "sl.scm.example.com", resource_record_name = "_a.sl.scm.example.com.", resource_record_type = "CNAME", resource_record_value = "_x.acm-validations.aws." },
        { domain_name = "git.scm.example.com", resource_record_name = "_a.git.scm.example.com.", resource_record_type = "CNAME", resource_record_value = "_y.acm-validations.aws." },
        { domain_name = "lfs.scm.example.com", resource_record_name = "_a.lfs.scm.example.com.", resource_record_type = "CNAME", resource_record_value = "_z.acm-validations.aws." },
      ]
    }
  }

  mock_resource "aws_s3_bucket" {
    defaults = {
      arn = "arn:aws:s3:::123456789012-mononoke-blobs"
    }
  }
}

mock_provider "random" {}

mock_provider "tls" {
  mock_data "tls_certificate" {
    defaults = {
      certificates = [{ sha1_fingerprint = "0000000000000000000000000000000000000000" }]
    }
  }
}

variables {
  region                         = "us-east-1"
  domain                         = "scm.example.com"
  control_plane_authorized_cidrs = ["203.0.113.7/32"]
}

run "application_load_balancer" {
  command = apply

  variables {
    certificate_validation_zone_id = "Z0000000EXAMPLE"
  }

  assert {
    condition     = output.helm_values.tls.mode == "loadBalancer" && output.helm_values.ingress.enabled
    error_message = "An application load balancer ends the clients' TLS at an Ingress."
  }

  assert {
    condition     = contains(keys(output.helm_values.ingress.annotations), "alb.ingress.kubernetes.io/certificate-arn") && contains(keys(output.helm_values.ingress.annotations), "alb.ingress.kubernetes.io/wafv2-acl-arn")
    error_message = "The Ingress needs the certificate and the request limit."
  }

  assert {
    condition     = alltrue([for name, service in output.helm_values.services : service.service.type == "ClusterIP" && length(service.service.annotations) == 0])
    error_message = "Behind the Ingress the Services carry nothing of a network load balancer."
  }

  assert {
    condition     = sort(keys(output.helm_values.services)) == tolist(["gitServer", "lfsServer", "mononoke"])
    error_message = "Service keys must be the chart's."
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
    condition     = length(aws_route53_record.certificate_validation) == 3 && length(aws_acm_certificate_validation.this) == 1
    error_message = "The certificate is validated through the zone."
  }

  assert {
    condition     = output.blobstore_url == "s3://123456789012-mononoke-blobs" && output.config_storage.object_store == { url = output.blobstore_url, region = "us-east-1" }
    error_message = "Unexpected bucket URL or region."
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
    condition     = aws_db_instance.this.deletion_protection && !aws_db_instance.this.skip_final_snapshot && aws_db_instance.this.final_snapshot_identifier == "mononoke-final" && !aws_db_instance.this.delete_automated_backups
    error_message = "The instance is protected, and a deletion leaves a snapshot and the backups."
  }

  assert {
    condition     = aws_db_instance.this.engine_version == "8.4" && aws_db_instance.this.backup_retention_period == 7 && !aws_db_instance.this.publicly_accessible
    error_message = "MySQL 8.4, private, with backups for point-in-time recovery."
  }

  assert {
    condition     = !aws_s3_bucket.blobs.force_destroy && aws_s3_bucket_versioning.blobs.versioning_configuration[0].status == "Enabled"
    error_message = "The bucket keeps versions and is never emptied by a destroy."
  }

  assert {
    condition = length(aws_s3_bucket_lifecycle_configuration.blobs.rule) == 1 && alltrue([
      for rule in aws_s3_bucket_lifecycle_configuration.blobs.rule :
      rule.noncurrent_version_expiration[0].noncurrent_days == 30 && alltrue([
        for expiration in rule.expiration :
        # Unset values are null, or what the mocked provider makes up.
        expiration.expired_object_delete_marker == true && coalesce(expiration.days, 0) == 0 && expiration.date == null
      ])
    ])
    error_message = "No lifecycle rule may delete a live object: the servers do not expire blobs."
  }

  assert {
    condition     = aws_eks_cluster.this.deletion_protection
    error_message = "The cluster is protected by default."
  }

  # Passwords stay out of the state, and are plain strings nothing rotates.

  assert {
    condition     = aws_db_instance.this.password == null && aws_db_instance.this.manage_master_user_password == null && aws_db_instance.this.password_wo_version == 1
    error_message = "The admin password must be a write-only argument, not a secret the service rotates."
  }

  assert {
    condition     = aws_secretsmanager_secret_version.database_password.secret_string == null && aws_secretsmanager_secret_version.database_admin_password.secret_string == null
    error_message = "The secret versions must take their data through the write-only argument."
  }

  assert {
    condition     = output.database_admin_password_secret == aws_secretsmanager_secret.database_password["database-admin-password"].arn
    error_message = "The admin password is in the module's own secret."
  }

  # Network.

  assert {
    condition     = length(aws_subnet.private) == 3 && length(aws_subnet.public) == 3 && alltrue([for subnet in aws_subnet.public : subnet.map_public_ip_on_launch == false])
    error_message = "Three zones by default; nothing gets a public address by being launched."
  }

  assert {
    condition     = aws_vpc_endpoint.s3.vpc_endpoint_type == "Gateway" && length(aws_vpc_endpoint.s3.route_table_ids) == 3
    error_message = "Blob traffic must reach S3 without the NAT gateways."
  }

  assert {
    condition     = aws_eks_cluster.this.vpc_config[0].public_access_cidrs == toset(["203.0.113.7/32"]) && aws_eks_cluster.this.encryption_config[0].resources == toset(["secrets"])
    error_message = "The control plane admits the given ranges only, and Secrets are encrypted with the module's key."
  }

  assert {
    condition     = length(output.helm_values.networkPolicy.ingressFrom) == 3 && length(output.helm_values.networkPolicy.egress.database) == 3
    error_message = "Only the load balancer's subnets reach the serving ports, and the servers reach the database's subnets."
  }

  assert {
    condition     = aws_eks_node_group.this.scaling_config[0].min_size == 3 && aws_eks_node_group.this.scaling_config[0].desired_size == 3
    error_message = "The node group has node_count_min nodes."
  }

  assert {
    condition     = jsonencode(output.helm_values) == jsonencode(jsondecode(file("${path.module}/../../chart/mononoke/values/example-terraform-eks.json")))
    error_message = "The chart's example values must be what this module outputs: regenerate chart/mononoke/values/example-terraform-eks.json."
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
    condition     = aws_db_instance.this.password_wo_version == 2 && aws_secretsmanager_secret_version.database_admin_password.secret_string_wo_version == 2 && aws_secretsmanager_secret_version.database_password.secret_string_wo_version == 1
    error_message = "The admin password has its own version."
  }

  assert {
    condition     = aws_db_instance.this.identifier == "mononoke-restored" && aws_db_instance.this.final_snapshot_identifier == "mononoke-final"
    error_message = "The instance takes the name it is given."
  }
}

run "cluster_unprotected" {
  command = apply

  variables {
    cluster_deletion_protection = false
  }

  assert {
    condition     = !aws_eks_cluster.this.deletion_protection
    error_message = "The cluster's protection follows its variable."
  }

  assert {
    condition     = aws_db_instance.this.deletion_protection && !aws_db_instance.this.skip_final_snapshot && !aws_s3_bucket.blobs.force_destroy
    error_message = "The database and the bucket must stay protected when the cluster is not."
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
      service.service.type == "LoadBalancer" && service.service.annotations["service.beta.kubernetes.io/aws-load-balancer-target-group-attributes"] == "preserve_client_ip.enabled=true"
    ])
    error_message = "Each server gets its own load balancer, which keeps client addresses."
  }

  assert {
    condition     = length(aws_acm_certificate.this) == 0 && length(aws_wafv2_web_acl.this) == 0
    error_message = "No certificate and no request limit when the servers end TLS."
  }

  assert {
    condition     = output.helm_values.networkPolicy.ingressFrom == [{ ipBlock = { cidr = "0.0.0.0/0" } }]
    error_message = "Clients reach the serving ports from their own addresses."
  }

  assert {
    condition     = jsonencode(output.helm_values) == jsonencode(jsondecode(file("${path.module}/../../chart/mononoke/values/example-terraform-eks-network.json")))
    error_message = "The chart's example values must be what this module outputs: regenerate chart/mononoke/values/example-terraform-eks-network.json."
  }
}
