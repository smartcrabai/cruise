# Plan-only checks against mocked providers. They need no AWS credentials and
# never call AWS.

mock_provider "aws" {
  override_during = plan

  mock_data "aws_partition" {
    defaults = { partition = "aws" }
  }

  mock_resource "aws_vpc" {
    defaults = {
      id  = "vpc-00000000000000001"
      arn = "arn:aws:ec2:us-east-1:123456789012:vpc/vpc-00000000000000001"
    }
  }

  mock_resource "aws_subnet" {
    defaults = {
      id  = "subnet-00000000000000001"
      arn = "arn:aws:ec2:us-east-1:123456789012:subnet/subnet-00000000000000001"
    }
  }

  mock_resource "aws_security_group" {
    defaults = {
      id  = "sg-00000000000000001"
      arn = "arn:aws:ec2:us-east-1:123456789012:security-group/sg-00000000000000001"
    }
  }

  mock_resource "aws_iam_role" {
    defaults = { arn = "arn:aws:iam::123456789012:role/cruise-microvm-test" }
  }

  mock_resource "aws_iam_policy" {
    defaults = { arn = "arn:aws:iam::123456789012:policy/cruise-microvm-test" }
  }

  mock_resource "aws_lambdacore_network_connector" {
    defaults = { arn = "arn:aws:lambda:us-east-1:123456789012:network-connector:cruise-microvm-test" }
  }

  mock_resource "aws_s3_bucket" {
    defaults = {
      arn = "arn:aws:s3:::cruise-microvm-123456789012-artifacts"
      id  = "cruise-microvm-123456789012-artifacts"
    }
  }
}

variables {
  account_id = "123456789012"
  region     = "us-east-1"
}

run "vpc_has_no_dns" {
  command = plan

  assert {
    condition = (
      !aws_vpc.isolated.enable_dns_support &&
      !aws_vpc.isolated.enable_dns_hostnames &&
      !aws_vpc.isolated.assign_generated_ipv6_cidr_block
    )
    error_message = "The isolated VPC must have DNS support, DNS hostnames and generated IPv6 disabled."
  }
}

run "subnet_has_no_public_address" {
  command = plan

  assert {
    condition     = !aws_subnet.isolated.map_public_ip_on_launch && !aws_subnet.isolated.assign_ipv6_address_on_creation
    error_message = "The isolated subnet must not assign public or IPv6 addresses."
  }
}

run "subnet_has_no_route_out" {
  command = plan

  assert {
    condition     = length(aws_route_table.isolated.route) == 0
    error_message = "The isolated route table must have no routes beyond the implicit local route."
  }

  assert {
    condition     = aws_route_table_association.isolated.subnet_id == aws_subnet.isolated.id
    error_message = "The route table must be associated with the isolated subnet."
  }
}

run "connector_group_is_empty" {
  command = plan

  assert {
    condition     = length(aws_security_group.connector.ingress) == 0 && length(aws_security_group.connector.egress) == 0
    error_message = "The connector security group must have no ingress or egress rules."
  }

  assert {
    condition = (
      toset(aws_lambdacore_network_connector.egress.configuration[0].vpc_egress_configuration[0].subnet_ids) == toset([aws_subnet.isolated.id]) &&
      toset(aws_lambdacore_network_connector.egress.configuration[0].vpc_egress_configuration[0].security_group_ids) == toset([aws_security_group.connector.id])
    )
    error_message = "The network connector must attach exactly the isolated subnet and exactly the empty security group."
  }
}

run "run_policy_has_no_pass_role" {
  command = plan

  assert {
    condition     = !strcontains(aws_iam_policy.run.policy, "iam:PassRole")
    error_message = "The run policy must not grant iam:PassRole."
  }

  assert {
    condition     = !strcontains(aws_iam_policy.run.policy, "\"iam:")
    error_message = "The run policy must not grant any IAM action."
  }
}

run "run_policy_does_not_pass_internet_egress" {
  command = plan

  assert {
    condition     = !strcontains(aws_iam_policy.run.policy, "aws:network-connector:aws-network-connector:INTERNET_EGRESS")
    error_message = "Only the image build may pass the AWS-managed internet egress connector."
  }
}

run "build_pass_role_names_only_builder" {
  command = plan

  assert {
    condition     = strcontains(aws_iam_policy.image_build.policy, aws_iam_role.image_builder.arn)
    error_message = "The image-build policy must pass the image builder role."
  }

  assert {
    condition     = !strcontains(aws_iam_policy.image_build.policy, "\"Resource\":\"*\"")
    error_message = "The image-build policy must not use a wildcard resource."
  }
}

run "run_policy_grants_the_tunnel_connector_and_auth_token" {
  command = plan

  assert {
    condition     = strcontains(aws_iam_policy.run.policy, "aws-network-connector:HTTP_INGRESS")
    error_message = "The run policy must grant the HTTP_INGRESS connector that the tunnel's endpoint is reached through."
  }

  assert {
    condition     = strcontains(aws_iam_policy.run.policy, "\"lambda:CreateMicrovmAuthToken\"")
    error_message = "The run policy must grant lambda:CreateMicrovmAuthToken, which the host uses to reach the endpoint."
  }
}

run "run_policy_names_only_the_exact_image" {
  command = plan

  assert {
    condition     = strcontains(aws_iam_policy.run.policy, "microvm-image:cruise-guest\"") && !strcontains(aws_iam_policy.run.policy, "microvm-image:cruise-guest-*")
    error_message = "The image scope must be the exact image name, not a prefix pattern."
  }
}

run "caller_roles_cannot_be_both_run_and_build" {
  command = plan

  variables {
    caller_role_names = { run = ["shared"], image_build = ["shared"] }
  }

  expect_failures = [var.caller_role_names]
}

run "caller_users_cannot_be_both_run_and_build" {
  command = plan

  variables {
    caller_user_names = { run = ["shared"], image_build = ["shared"] }
  }

  expect_failures = [var.caller_user_names]
}

run "budget_is_optional" {
  command = plan

  assert {
    condition     = length(aws_budgets_budget.monthly) == 0
    error_message = "No budget is created unless budget_limit_usd is set."
  }
}

run "budget_when_requested" {
  command = plan

  variables {
    budget_limit_usd           = 10
    budget_notification_emails = ["ops@example.invalid"]
  }

  assert {
    condition     = length(aws_budgets_budget.monthly) == 1 && aws_budgets_budget.monthly[0].limit_amount == "10"
    error_message = "A budget with the requested limit must be created when budget_limit_usd is set."
  }
}
