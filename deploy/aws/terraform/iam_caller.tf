# Two caller policies so that running a task never needs image-build rights,
# and building an image never needs run rights.
#
# The run policy grants no iam:PassRole. The image-build policy grants
# iam:PassRole only for the image builder role. This module creates no VM
# execution role. These statements do not limit what other policies on the same
# principal allow. Use dedicated principals, or a permissions boundary or an
# explicit deny, if that matters to you (unverified on AWS).

resource "aws_iam_policy" "run" {
  name        = "${local.name}-run"
  description = "Run, inspect and stop MicroVMs of this module's image. Grants no iam:PassRole; other policies on the principal may."

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "RunOwnImage"
        Effect   = "Allow"
        Action   = ["lambda:RunMicrovm", "lambda:GetMicrovm", "lambda:CreateMicrovmAuthToken", "lambda:TerminateMicrovm", "lambda:GetMicrovmImage", "lambda:GetMicrovmImageVersion"]
        Resource = local.image_arns
      },
      {
        Sid       = "PassIsolatedConnectorOnly"
        Effect    = "Allow"
        Action    = ["lambda:PassNetworkConnector", "lambda:GetNetworkConnector"]
        Resource  = concat([local.connector_arn], local.ingress_connector_arns)
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
      {
        Sid       = "CheckForExistingMicrovms"
        Effect    = "Allow"
        Action    = ["lambda:ListMicrovms"]
        Resource  = "*"
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
    ]
  })
}

resource "aws_iam_policy" "image_build" {
  name        = "${local.name}-image-build"
  description = "Build MicroVM images of this module. Needed only by the image build, not by runs."

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        # CreateMicrovmImage has no resource type in the service authorization
        # reference, so it can only be allowed on *. The image-build caller is a
        # dedicated principal, and creation is still confined to the region.
        Sid       = "CreateImage"
        Effect    = "Allow"
        Action    = ["lambda:CreateMicrovmImage"]
        Resource  = "*"
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
      {
        Sid       = "UpdateAndTagOwnImage"
        Effect    = "Allow"
        Action    = ["lambda:UpdateMicrovmImage", "lambda:TagResource"]
        Resource  = local.image_arns
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
      {
        Sid       = "ReadOwnBuild"
        Effect    = "Allow"
        Action    = ["lambda:GetMicrovmImage", "lambda:GetMicrovmImageVersion", "lambda:GetMicrovmImageBuild"]
        Resource  = local.image_arns
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
      {
        Sid       = "PassBuildConnectors"
        Effect    = "Allow"
        Action    = ["lambda:PassNetworkConnector", "lambda:GetNetworkConnector"]
        Resource  = [local.internet_egress_connector_arn]
        Condition = { StringEquals = { "aws:RequestedRegion" = var.region } }
      },
      {
        Sid       = "PassImageBuilderRole"
        Effect    = "Allow"
        Action    = ["iam:PassRole"]
        Resource  = [aws_iam_role.image_builder.arn]
        Condition = { StringEquals = { "iam:PassedToService" = "lambda.amazonaws.com" } }
      },
      {
        Sid      = "UploadBuildInput"
        Effect   = "Allow"
        Action   = ["s3:PutObject"]
        Resource = ["${aws_s3_bucket.artifacts.arn}/${local.artifact_key}"]
      },
    ]
  })
}

resource "aws_iam_role_policy_attachment" "run_roles" {
  for_each   = toset(var.caller_role_names.run)
  role       = each.value
  policy_arn = aws_iam_policy.run.arn
}

resource "aws_iam_role_policy_attachment" "image_build_roles" {
  for_each   = toset(var.caller_role_names.image_build)
  role       = each.value
  policy_arn = aws_iam_policy.image_build.arn
}

resource "aws_iam_user_policy_attachment" "run_users" {
  for_each   = toset(var.caller_user_names.run)
  user       = each.value
  policy_arn = aws_iam_policy.run.arn
}

resource "aws_iam_user_policy_attachment" "image_build_users" {
  for_each   = toset(var.caller_user_names.image_build)
  user       = each.value
  policy_arn = aws_iam_policy.image_build.arn
}
