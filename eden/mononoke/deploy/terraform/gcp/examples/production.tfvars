# The module's defaults, spelt out: a regional cluster with a node in each
# of three zones, and a database with a standby in a second zone.
#
# Rough fixed cost, us-central1, list prices recalled and not quoted from a
# price sheet: about $860 a month.
#   control plane (regional)                     $73
#   3 x e2-standard-4 nodes, 50 GB disks        $310  (to $620 at 6 nodes)
#   database, 4 vCPU / 16 GB, 100 GB, standby   $440
#   load balancer rule, NAT gateway, policy      $35
# On top: egress for clones (about $0.12/GB), bucket storage including 30
# days of old versions and of deleted objects, logs, metric samples.

project = "example-project"
region  = "us-central1"
domain  = "scm.example.com"
# Where you run kubectl, helm and terraform from.
control_plane_authorized_cidrs = ["203.0.113.7/32"]
# The Cloud DNS zone of the domain, if the project has it.
dns_zone = "example-zone"

node_machine_type = "e2-standard-4"
node_count_min    = 3
node_count_max    = 6

database_tier              = "db-custom-4-16384"
database_high_availability = true
database_storage_gb        = 100
