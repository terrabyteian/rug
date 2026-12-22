terraform {
  required_version = ">= 1.0"

  # No backend block here — detected as a root module from its
  # .terraform.lock.hcl and terraform.tfstate.

  required_providers {
    null = {
      source  = "hashicorp/null"
      version = "~> 3.0"
    }
  }
}

resource "null_resource" "api_gateway" {
  triggers = {
    stage = var.stage
  }

  provisioner "local-exec" {
    command = "echo 'Deploying API Gateway: stage=${var.stage}'"
  }
}
