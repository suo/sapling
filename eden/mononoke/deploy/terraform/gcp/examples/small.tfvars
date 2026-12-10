# A first evaluation: everything in one zone, small nodes, a database
# without a standby. A zone or a node lost is an outage, and the database's
# zone lost is one until Google restores it. Backups, deletion protection
# and the bucket's versioning are the same as in production.tfvars.
#
# Use the chart's values/small.yaml with it: the chart's defaults do not fit
# on these nodes.
#
# Rough fixed cost, us-central1, list prices recalled and not quoted from a
# price sheet: about $320 a month.
#   control plane (zonal)                        $73  (the first zonal cluster
#                                                      of a billing account is
#                                                      free)
#   2 x e2-standard-2 nodes, 30 GB disks        $105
#   database, 2 vCPU / 8 GB, 20 GB, no standby  $105
#   load balancer rule, NAT gateway, policy      $35
# On top: egress for clones (about $0.12/GB), bucket storage, logs.

project = "example-project"
region  = "us-central1"
domain  = "scm.example.com"
# Where you run kubectl, helm and terraform from.
control_plane_authorized_cidrs = ["203.0.113.7/32"]

cluster_zone      = "us-central1-a"
node_machine_type = "e2-standard-2"
node_disk_gb      = 30
node_count_min    = 2
node_count_max    = 3

database_tier              = "db-custom-2-8192"
database_high_availability = false
database_storage_gb        = 20
database_max_connections   = 400
