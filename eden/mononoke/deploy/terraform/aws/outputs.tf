# Outputs shared with ../gcp have the same name and meaning there.

output "cluster_name" {
  description = "Name of the Kubernetes cluster."
  value       = aws_eks_cluster.this.name
}

output "cluster_endpoint" {
  description = "Address of the Kubernetes API."
  value       = aws_eks_cluster.this.endpoint
}

output "kubeconfig_command" {
  description = "Command that adds the cluster to the local kubeconfig."
  value       = "aws eks update-kubeconfig --name ${aws_eks_cluster.this.name} --region ${var.region}"
}

output "image_repository" {
  description = "Where to push the server image."
  value       = aws_ecr_repository.images.repository_url
}

output "image_registry_login_command" {
  description = "Command that lets podman or docker push to image_repository."
  value       = "aws ecr get-login-password --region ${var.region} | podman login -u AWS --password-stdin ${split("/", aws_ecr_repository.images.repository_url)[0]}"
}

output "database_host" {
  description = "Private address of the database."
  value       = aws_db_instance.this.address
}

output "database_port" {
  description = "Port of the database."
  value       = aws_db_instance.this.port
}

output "database_name" {
  description = "The database Mononoke uses."
  value       = aws_db_instance.this.db_name
}

output "database_user" {
  description = "The database user the servers connect as."
  value       = var.database_user
}

output "database_password_secret" {
  description = "The secret in the cloud's secret store that holds the password of database_user."
  value       = aws_secretsmanager_secret.database_password["database-password"].arn
}

output "database_password_command" {
  description = "Command that prints the password of database_user."
  value       = "aws secretsmanager get-secret-value --region ${var.region} --secret-id ${aws_secretsmanager_secret.database_password["database-password"].name} --query SecretString --output text"
}

output "database_admin_user" {
  description = "The database user that owns the schema."
  value       = aws_db_instance.this.username
}

output "database_admin_password_secret" {
  description = "The secret in the cloud's secret store that holds the password of database_admin_user."
  value       = aws_secretsmanager_secret.database_password["database-admin-password"].arn
}

output "database_admin_password_command" {
  description = "Command that prints the password of database_admin_user."
  value       = "aws secretsmanager get-secret-value --region ${var.region} --secret-id ${aws_secretsmanager_secret.database_password["database-admin-password"].name} --query SecretString --output text"
}

output "bucket_name" {
  description = "Name of the blob bucket."
  value       = aws_s3_bucket.blobs.bucket
}

output "blobstore_url" {
  description = "The bucket as an object store URL."
  value       = "s3://${aws_s3_bucket.blobs.bucket}"
}

output "workload_identity" {
  description = "The cloud identity the servers act as."
  value       = aws_iam_role.mononoke.arn
}

output "hostnames" {
  description = "Host name of each server."
  value       = local.hostnames
}

output "certificate" {
  description = "The certificate the load balancer presents; null when the servers end the clients' TLS."
  value       = local.application_lb ? aws_acm_certificate.this[0].arn : null
}

output "vpc_id" {
  description = "The network, which the AWS Load Balancer Controller is installed with."
  value       = aws_vpc.this.id
}

output "oidc_provider_arn" {
  description = "The cluster's OIDC provider, for the IAM roles of add-ons such as the AWS Load Balancer Controller."
  value       = aws_iam_openid_connect_provider.this.arn
}

output "database_bookmarks_name" {
  description = "The database of the bookmarks tables."
  value       = local.database_bookmarks_name
}

output "config_storage" {
  description = "The storage section of the input of render_config.py."
  value = {
    object_store = { url = "s3://${aws_s3_bucket.blobs.bucket}", region = var.region }
    metadata = {
      mysql = {
        host               = aws_db_instance.this.address
        port               = aws_db_instance.this.port
        database           = aws_db_instance.this.db_name
        bookmarks_database = local.database_bookmarks_name
        user_file          = "${local.database_secret_dir}/username"
        password_file      = "${local.database_secret_dir}/password"
      }
    }
  }
}

output "helm_values" {
  description = "Values for the Helm chart, to pass after values/eks.yaml."
  value = {
    image = {
      repository = aws_ecr_repository.images.repository_url
    }
    serviceAccount = {
      name = var.kubernetes_service_account
      annotations = {
        "eks.amazonaws.com/role-arn" = aws_iam_role.mononoke.arn
      }
    }
    database = {
      host          = aws_db_instance.this.address
      port          = aws_db_instance.this.port
      name          = aws_db_instance.this.db_name
      bookmarksName = local.database_bookmarks_name
      secretName    = var.kubernetes_database_secret
      # Encrypted, server not verified. To verify it, give the chart the
      # RDS certificate bundle (database.caSecretName, tlsMode verify-identity).
      tlsMode = var.database_require_tls ? "required" : "disabled"
    }
    migrations = {
      secretName = var.kubernetes_database_admin_secret
    }
    tls = {
      mode = local.application_lb ? "loadBalancer" : "server"
    }
    networkPolicy = {
      # Who may reach the serving ports. application: the load balancer,
      # which lives in the public subnets. network: clients keep their own
      # addresses.
      ingressFrom = [
        for cidr in(local.application_lb ? [for subnet in aws_subnet.public : subnet.cidr_block] : ["0.0.0.0/0"]) :
        { ipBlock = { cidr = cidr } }
      ]
      egress = {
        database = [for subnet in aws_subnet.private : { ipBlock = { cidr = subnet.cidr_block } }]
      }
    }
    ingress = {
      enabled = local.application_lb
      hosts   = local.hostnames
      annotations = local.application_lb ? merge(
        { "alb.ingress.kubernetes.io/certificate-arn" = aws_acm_certificate.this[0].arn },
        length(aws_wafv2_web_acl.this) > 0 ? { "alb.ingress.kubernetes.io/wafv2-acl-arn" = aws_wafv2_web_acl.this[0].arn } : {},
      ) : {}
    }
    services = {
      for key, hostname in local.hostnames : key => merge(
        key == "lfsServer" ? { publicUrl = "https://${hostname}/" } : {},
        {
          service = local.application_lb ? {
            type                  = "ClusterIP"
            externalTrafficPolicy = ""
            annotations           = {}
            } : {
            type                  = "LoadBalancer"
            externalTrafficPolicy = "Local"
            annotations = {
              "service.beta.kubernetes.io/aws-load-balancer-type"            = "external"
              "service.beta.kubernetes.io/aws-load-balancer-nlb-target-type" = "ip"
              "service.beta.kubernetes.io/aws-load-balancer-scheme"          = "internet-facing"
              # Keeps the client's address, which the servers' limit on
              # failed logins counts by.
              "service.beta.kubernetes.io/aws-load-balancer-target-group-attributes" = "preserve_client_ip.enabled=true"
            }
          }
        },
      )
    }
  }
}
