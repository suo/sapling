# RDS for MySQL in the private subnets, reachable from the cluster only, with
# automated backups, which give point-in-time recovery.

resource "aws_db_subnet_group" "this" {
  name       = var.name
  subnet_ids = [for subnet in aws_subnet.private : subnet.id]
  tags       = local.tags
}

resource "aws_security_group" "database" {
  name        = "${var.name}-database"
  description = "MySQL from the ${var.name} cluster"
  vpc_id      = aws_vpc.this.id
  tags        = local.tags
}

resource "aws_vpc_security_group_ingress_rule" "database" {
  security_group_id            = aws_security_group.database.id
  description                  = "MySQL from pods and nodes"
  referenced_security_group_id = aws_eks_cluster.this.vpc_config[0].cluster_security_group_id
  ip_protocol                  = "tcp"
  from_port                    = 3306
  to_port                      = 3306
}

resource "aws_db_parameter_group" "this" {
  name   = var.name
  family = "mysql${var.database_version}"
  tags   = local.tags

  parameter {
    name  = "require_secure_transport"
    value = var.database_require_tls ? "1" : "0"
  }

  parameter {
    name  = "max_connections"
    value = var.database_max_connections
  }

  parameter {
    name  = "slow_query_log"
    value = "1"
  }

  parameter {
    name  = "long_query_time"
    value = "2"
  }

  parameter {
    name  = "character_set_server"
    value = "utf8mb4"
  }

  parameter {
    name  = "collation_server"
    value = "utf8mb4_0900_bin"
  }
}

# One password for the user that owns the schema, one for the servers' user.
# Ephemeral: generated in memory on each run and written only when
# the password's version variable changes, so no state file ever holds them.
ephemeral "random_password" "database_admin" {
  length  = 32
  special = false
}

ephemeral "random_password" "database" {
  length  = 32
  special = false
}

resource "aws_db_instance" "this" {
  identifier     = coalesce(var.database_instance_name, var.name)
  engine         = "mysql"
  engine_version = var.database_version
  instance_class = var.database_tier

  # The user that owns the schema. The schema migration creates the second
  # database and the servers' user, which RDS has no API for.
  db_name             = var.database_name
  username            = var.database_admin_user
  password_wo         = ephemeral.random_password.database_admin.result
  password_wo_version = var.database_admin_password_version

  allocated_storage     = var.database_storage_gb
  max_allocated_storage = var.database_storage_gb * 10
  storage_type          = "gp3"
  storage_encrypted     = true

  multi_az               = var.database_high_availability
  db_subnet_group_name   = aws_db_subnet_group.this.name
  vpc_security_group_ids = [aws_security_group.database.id]
  parameter_group_name   = aws_db_parameter_group.this.name
  publicly_accessible    = false

  backup_retention_period = var.database_backup_retention_days
  backup_window           = "03:00-04:00"
  maintenance_window      = "sun:04:30-sun:05:30"
  copy_tags_to_snapshot   = true

  # A deletion, should one ever get through, leaves a snapshot and the
  # automated backups behind.
  deletion_protection       = var.database_deletion_protection
  skip_final_snapshot       = false
  final_snapshot_identifier = "${var.name}-final"
  delete_automated_backups  = false

  performance_insights_enabled    = true
  enabled_cloudwatch_logs_exports = ["error", "slowquery"]
  auto_minor_version_upgrade      = true

  tags = local.tags

  # A destroy, or a change that would replace the instance, fails when it is
  # planned, before anything else is touched.
  lifecycle {
    prevent_destroy = true
  }
}

# The passwords, as plain strings, for whoever creates the Kubernetes
# Secrets from them. Nothing rotates them but their version variables.
resource "aws_secretsmanager_secret" "database_password" {
  for_each = toset(["database-admin-password", "database-password"])

  name = "${var.name}-${each.key}"
  tags = local.tags
}

resource "aws_secretsmanager_secret_version" "database_admin_password" {
  secret_id                = aws_secretsmanager_secret.database_password["database-admin-password"].id
  secret_string_wo         = ephemeral.random_password.database_admin.result
  secret_string_wo_version = var.database_admin_password_version

  # The same run sets the password of the instance.
  depends_on = [aws_db_instance.this]
}

resource "aws_secretsmanager_secret_version" "database_password" {
  secret_id                = aws_secretsmanager_secret.database_password["database-password"].id
  secret_string_wo         = ephemeral.random_password.database.result
  secret_string_wo_version = var.database_password_version
}
