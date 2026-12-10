# The certificate for the three host names.
#
# application: a certificate from AWS Certificate Manager for the HTTPS load
# balancer that the AWS Load Balancer Controller creates from the chart's
# Ingress. The load balancer's address exists only once that Ingress does,
# so the host names' DNS records are not made here: point them at it by hand
# or with a controller such as external-dns.
# network: the servers present their own certificate, which this module does
# not make.

resource "aws_acm_certificate" "this" {
  count = local.application_lb ? 1 : 0

  domain_name               = local.hostnames.mononoke
  subject_alternative_names = [local.hostnames.gitServer, local.hostnames.lfsServer]
  validation_method         = "DNS"
  tags                      = local.tags

  lifecycle {
    create_before_destroy = true
  }
}

# Keyed by host name, which is known before the certificate exists.
resource "aws_route53_record" "certificate_validation" {
  for_each = local.application_lb && var.certificate_validation_zone_id != null ? local.hostnames : {}

  zone_id = var.certificate_validation_zone_id
  name = one([
    for option in aws_acm_certificate.this[0].domain_validation_options :
    option.resource_record_name if option.domain_name == each.value
  ])
  type = one([
    for option in aws_acm_certificate.this[0].domain_validation_options :
    option.resource_record_type if option.domain_name == each.value
  ])
  records = [one([
    for option in aws_acm_certificate.this[0].domain_validation_options :
    option.resource_record_value if option.domain_name == each.value
  ])]
  ttl             = 60
  allow_overwrite = true
}

resource "aws_acm_certificate_validation" "this" {
  count = local.application_lb && var.certificate_validation_zone_id != null ? 1 : 0

  certificate_arn         = aws_acm_certificate.this[0].arn
  validation_record_fqdns = [for record in aws_route53_record.certificate_validation : record.fqdn]
}
