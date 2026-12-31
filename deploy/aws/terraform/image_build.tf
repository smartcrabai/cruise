# Role that the image build runs as. Lambda assumes it while building; it is
# not attached to any MicroVM, so a running VM has no AWS permissions.
resource "aws_iam_role" "image_builder" {
  name = "${local.name}-image-builder"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "lambda.amazonaws.com" }
      Action    = "sts:AssumeRole"
      Condition = {
        StringEquals = { "aws:SourceAccount" = var.account_id }
        ArnLike      = { "aws:SourceArn" = local.image_arns }
      }
    }]
  })
}

resource "aws_iam_role_policy" "image_builder" {
  name = "read-input-write-build-log"
  role = aws_iam_role.image_builder.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "ReadBuildInput"
        Effect   = "Allow"
        Action   = ["s3:GetObject", "s3:GetObjectVersion"]
        Resource = "${aws_s3_bucket.artifacts.arn}/${local.artifact_key}"
      },
      {
        Sid      = "WriteBuildLog"
        Effect   = "Allow"
        Action   = ["logs:CreateLogGroup"]
        Resource = aws_cloudwatch_log_group.image_build.arn
      },
      {
        Sid      = "WriteBuildLogStream"
        Effect   = "Allow"
        Action   = ["logs:CreateLogStream", "logs:PutLogEvents"]
        Resource = "${aws_cloudwatch_log_group.image_build.arn}:log-stream:*"
      },
    ]
  })
}

# Unverified on AWS: the log group name the image build writes to. If the
# service uses a different group, the build cannot write its log.
resource "aws_cloudwatch_log_group" "image_build" {
  name              = "/aws/lambda-microvms/${var.image_name}"
  retention_in_days = 30
}
