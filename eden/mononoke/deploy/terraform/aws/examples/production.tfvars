# The module's defaults, spelt out. Rough fixed cost, us-east-1, list prices
# recalled and not quoted from a price sheet: about $1,150 a month, of
# which the three nodes are about $440, the database with its standby about
# $510, and the three NAT gateways about $100.

region = "us-east-1"
domain = "scm.example.com"
# Where you run kubectl, helm and terraform from.
control_plane_authorized_cidrs = ["203.0.113.7/32"]
# The Route 53 zone of the domain, to validate the certificate in.
certificate_validation_zone_id = "Z0000000EXAMPLE"

node_machine_type = "m7i.xlarge"
node_count_min    = 3
node_count_max    = 6

database_tier              = "db.m7g.xlarge"
database_high_availability = true
database_storage_gb        = 100
