# A deployment that nothing outside its network can reach: an internal load
# balancer per server, the Kubernetes API by its DNS name, and no NAT. The
# sizes are those of small.tfvars, and mean the same: one zone, no standby.
#
# Use the chart's values/gke-private.yaml and values/small.yaml with it.
#
# Clients are inside the network, or in a network connected to it
# (internal_client_cidrs). kubectl and helm reach the cluster from anywhere,
# as an IAM identity that may: there are no addresses to list. Without NAT
# nothing is fetched from the internet: see enable_nat in variables.tf.
#
# Rough fixed cost, us-central1, list prices recalled and not quoted from a
# price sheet: about $300 a month.
#   control plane (zonal)                        $73  (the first zonal cluster
#                                                      of a billing account is
#                                                      free)
#   2 x e2-standard-2 nodes, 30 GB disks        $105
#   database, 2 vCPU / 8 GB, 20 GB, no standby  $105
#   3 internal forwarding rules                  $18  (estimate: a project's
#                                                      first five rules are
#                                                      charged as one)
#   private DNS zone                               $1  (estimate)
# Not charged, as far as recalled: reserved private addresses, Private
# Google Access, traffic between clients and servers in one zone.
# Against small.tfvars there is no NAT gateway and no request limit policy.
# On top: bucket storage, logs, traffic between zones (about $0.01/GB).

project = "example-project"
region  = "us-central1"
# A domain of the deployment's own: inside the network, the private zone
# answers for every name under it.
domain = "scm.internal.example.com"

load_balancer        = "internal"
control_plane_access = "dns"
enable_nat           = false
# Other subnets, and networks connected to this one, whose clients may
# reach the servers. The node and pod ranges always may.
internal_client_cidrs = []
# Networks that have no route to this one are served through Private
# Service Connect instead: name the projects that may connect, each with
# the most endpoints it may have connected to one server (the README's
# private mode section has the rest).
# psc_consumer_projects = {
#   "consumer-project-a" = 4
#   "consumer-project-b" = 4
# }

cluster_zone      = "us-central1-a"
node_machine_type = "e2-standard-2"
node_disk_gb      = 30
node_count_min    = 2
node_count_max    = 3

database_tier              = "db-custom-2-8192"
database_high_availability = false
database_storage_gb        = 20
database_max_connections   = 400
