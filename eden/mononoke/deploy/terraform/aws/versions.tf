terraform {
  # Write-only arguments and ephemeral values keep the database passwords
  # out of the state.
  required_version = ">= 1.11"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.75"
    }
    random = {
      source  = "hashicorp/random"
      version = "~> 3.7"
    }
    tls = {
      source  = "hashicorp/tls"
      version = "~> 4.0"
    }
  }

  # The state names every resource and must outlive every laptop: keep it in
  # a versioned bucket that few can read. `terraform init` asks for the
  # bucket; see backend.hcl.example and the operator README.
  backend "s3" {}
}
