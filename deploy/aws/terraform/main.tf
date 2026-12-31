provider "aws" {
  region              = var.region
  allowed_account_ids = [var.account_id]

  default_tags {
    tags = merge(var.tags, {
      Project   = var.name_prefix
      ManagedBy = "terraform"
    })
  }
}

data "aws_partition" "current" {}

locals {
  partition = data.aws_partition.current.partition
  name      = var.name_prefix

  # Network connectors and images are region-scoped. The image is named exactly
  # (no wildcard), so a deployment with a longer prefix never matches this one.
  image_arn  = "arn:${local.partition}:lambda:${var.region}:${var.account_id}:microvm-image:${var.image_name}"
  image_arns = [local.image_arn, "${local.image_arn}:*"]

  connector_arn = aws_lambdacore_network_connector.egress.arn
  # HTTP_INGRESS carries the host's tunnel to the VM's endpoint (DESIGN §3.2).
  # NO_INGRESS stays granted until R1 shows whether a run must name it at all.
  ingress_connector_arns = [
    "arn:${local.partition}:lambda:${var.region}:aws:network-connector:aws-network-connector:HTTP_INGRESS",
    "arn:${local.partition}:lambda:${var.region}:aws:network-connector:aws-network-connector:NO_INGRESS",
  ]
  # The image build uses this AWS-managed connector when it is not given one.
  # Only the build policy may pass it.
  #
  # OPEN ITEM (unverified on AWS, MUST be checked before any isolation claim):
  # whether RunMicrovm without a connector also defaults to INTERNET_EGRESS, and
  # whether lambda:PassNetworkConnector is checked on that default. If it
  # defaults that way and the permission is not checked, this run policy does
  # not stop a run that omits the isolated connector. No condition key is
  # assumed here; see docs/*/microvm.md.
  internet_egress_connector_arn = "arn:${local.partition}:lambda:${var.region}:aws:network-connector:aws-network-connector:INTERNET_EGRESS"

  artifact_key = "build-input/input.zip"
}

resource "aws_vpc" "isolated" {
  cidr_block                       = var.vpc_cidr
  enable_dns_support               = false
  enable_dns_hostnames             = false
  assign_generated_ipv6_cidr_block = false

  tags = { Name = "${local.name}-isolated" }
}

resource "aws_subnet" "isolated" {
  vpc_id                          = aws_vpc.isolated.id
  cidr_block                      = var.subnet_cidr
  availability_zone_id            = var.availability_zone_id
  map_public_ip_on_launch         = false
  assign_ipv6_address_on_creation = false

  tags = { Name = "${local.name}-isolated" }
}

# No routes: the only route is the implicit local one. No internet gateway,
# NAT gateway or peering is created in this module.
resource "aws_route_table" "isolated" {
  vpc_id = aws_vpc.isolated.id
  route  = []

  tags = { Name = "${local.name}-isolated" }
}

resource "aws_route_table_association" "isolated" {
  subnet_id      = aws_subnet.isolated.id
  route_table_id = aws_route_table.isolated.id
}

# With no ingress or egress rules, the connector can neither receive nor send
# traffic on its own. Relayed traffic is handled by the Cruise host, not AWS.
resource "aws_security_group" "connector" {
  name        = "${local.name}-connector"
  description = "No ingress or egress for the MicroVM network connector"
  vpc_id      = aws_vpc.isolated.id
  ingress     = []
  egress      = []

  tags = { Name = "${local.name}-connector" }
}

resource "aws_iam_role" "connector_operator" {
  name = "${local.name}-connector-operator"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "lambda.amazonaws.com" }
      Action    = "sts:AssumeRole"
      # Reported by the PoC, not re-verified here: the connector's operator role
      # cannot receive aws:SourceAccount, and a condition here made creation
      # fail. Unverified in this change.
    }]
  })
}

resource "aws_iam_role_policy" "connector_operator" {
  name = "isolated-eni-only"
  role = aws_iam_role.connector_operator.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid    = "CreateOnlyInIsolatedSubnetAndGroup"
        Effect = "Allow"
        Action = "ec2:CreateNetworkInterface"
        Resource = [
          "arn:${local.partition}:ec2:${var.region}:${var.account_id}:network-interface/*",
          aws_subnet.isolated.arn,
          aws_security_group.connector.arn,
        ]
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
      {
        Sid      = "ManageOnlyConnectorENI"
        Effect   = "Allow"
        Action   = ["ec2:CreateTags", "ec2:DeleteNetworkInterface"]
        Resource = "arn:${local.partition}:ec2:${var.region}:${var.account_id}:network-interface/*"
        Condition = {
          StringEquals = {
            "aws:RequestedRegion"         = var.region
            "ec2:ManagedResourceOperator" = "network-connectors.lambda.amazonaws.com"
          }
          ArnEquals = { "ec2:Vpc" = aws_vpc.isolated.arn }
        }
      },
      {
        Sid       = "DescribeRegionalNetwork"
        Effect    = "Allow"
        Action    = ["ec2:DescribeNetworkInterfaces", "ec2:DescribeSubnets", "ec2:DescribeSecurityGroups", "ec2:DescribeVpcs"]
        Resource  = "*"
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
    ]
  })
}

resource "aws_lambdacore_network_connector" "egress" {
  name          = "${local.name}-egress"
  operator_role = aws_iam_role.connector_operator.arn

  configuration {
    vpc_egress_configuration {
      associated_compute_resource_types = ["MicroVm"]
      network_protocol                  = "IPv4"
      subnet_ids                        = [aws_subnet.isolated.id]
      security_group_ids                = [aws_security_group.connector.id]
    }
  }

  depends_on = [
    aws_iam_role_policy.connector_operator,
    aws_route_table_association.isolated,
  ]
}
