output "region" {
  value = var.region
}

output "image_arn" {
  description = "ARN of the one image the run and image-build policies allow."
  value       = local.image_arn
}

output "connector_arn" {
  description = "Network connector ARN for microvm.egress_connector_arn. Its subnet has no route out."
  value       = local.connector_arn
}

output "vpc_id" {
  value = aws_vpc.isolated.id
}

output "subnet_id" {
  value = aws_subnet.isolated.id
}

output "security_group_id" {
  value = aws_security_group.connector.id
}

output "artifact_bucket" {
  value = aws_s3_bucket.artifacts.id
}

output "artifact_key" {
  value = local.artifact_key
}

output "image_builder_role_arn" {
  description = "Role that the image build assumes. Not attached to any MicroVM."
  value       = aws_iam_role.image_builder.arn
}

output "run_policy_arn" {
  value = aws_iam_policy.run.arn
}

output "image_build_policy_arn" {
  value = aws_iam_policy.image_build.arn
}
