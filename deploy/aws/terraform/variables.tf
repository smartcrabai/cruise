variable "account_id" {
  description = "AWS account ID that owns every resource. The provider refuses any other account."
  type        = string

  validation {
    condition     = can(regex("^[0-9]{12}$", var.account_id))
    error_message = "account_id must be a 12-digit AWS account ID."
  }
}

variable "region" {
  description = "Region that supports Lambda MicroVM network connectors and images."
  type        = string

  validation {
    condition     = can(regex("^[a-z]{2}(-[a-z]+)+-[0-9]$", var.region))
    error_message = "region must look like an AWS region name, for example us-east-1."
  }
}

variable "image_name" {
  description = "Exact name of the MicroVM image built from deploy/aws/image/Dockerfile. Run and build policies allow only this name, not a prefix."
  type        = string
  default     = "cruise-guest"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{0,62}$", var.image_name))
    error_message = "image_name must be 1-63 characters: lowercase letters, digits and hyphens, starting with a letter."
  }
}

variable "name_prefix" {
  description = "Prefix for every resource name. Also the value of the Project tag, which the budget filter uses."
  type        = string
  default     = "cruise-microvm"

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{0,30}$", var.name_prefix))
    error_message = "name_prefix must be 1-31 characters: lowercase letters, digits and hyphens, starting with a letter."
  }
}

variable "availability_zone_id" {
  description = "Availability Zone ID of the connector subnet, for example use1-az4. Null lets AWS choose, which can pick a zone that does not support MicroVMs; creating the network connector then fails."
  type        = string
  default     = null
}

variable "vpc_cidr" {
  description = "IPv4 CIDR of the isolated VPC. Nothing is routed out of it."
  type        = string
  default     = "10.166.0.0/24"
}

variable "subnet_cidr" {
  description = "IPv4 CIDR of the isolated subnet. Must lie inside vpc_cidr."
  type        = string
  default     = "10.166.0.0/26"
}

variable "tags" {
  description = "Extra tags added to every resource."
  type        = map(string)
  default     = {}
}

variable "caller_role_names" {
  description = "IAM role names that get the run policy and the image-build policy. Attach them only to principals you trust with MicroVM runs."
  type        = object({ run = list(string), image_build = list(string) })
  default     = { run = [], image_build = [] }

  validation {
    condition     = length(setintersection(var.caller_role_names.run, var.caller_role_names.image_build)) == 0
    error_message = "A role must not appear in both run and image_build; keep run and build principals separate."
  }
}

variable "caller_user_names" {
  description = "IAM user names that get the run policy and the image-build policy. Prefer roles reached through IAM Identity Center or assume-role."
  type        = object({ run = list(string), image_build = list(string) })
  default     = { run = [], image_build = [] }

  validation {
    condition     = length(setintersection(var.caller_user_names.run, var.caller_user_names.image_build)) == 0
    error_message = "A user must not appear in both run and image_build; keep run and build principals separate."
  }
}

variable "budget_limit_usd" {
  description = "Monthly cost budget in USD for resources carrying the Project tag. Null creates no budget. It covers only what this module creates and what is tagged; MicroVMs and images created at run time are not tagged by this module, and the Project cost allocation tag must be activated in Billing. AWS Budgets only notifies; it does not stop runs."
  type        = number
  default     = null

  validation {
    condition     = var.budget_limit_usd == null ? true : var.budget_limit_usd > 0
    error_message = "budget_limit_usd must be positive when set."
  }
}

variable "budget_notification_emails" {
  description = "Addresses that receive budget alerts. Required when budget_limit_usd is set."
  type        = list(string)
  default     = []

  validation {
    condition     = alltrue([for address in var.budget_notification_emails : can(regex("^[^@[:space:]]+@[^@[:space:]]+$", address))])
    error_message = "Each budget notification address must look like an email address."
  }
}
