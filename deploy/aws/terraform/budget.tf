# Alerts only. AWS Budgets cannot stop a MicroVM, and nothing in this module
# caps spend. Coverage is limited to resources carrying the Project tag; see
# the budget_limit_usd variable.
resource "aws_budgets_budget" "monthly" {
  count = var.budget_limit_usd == null ? 0 : 1

  name         = "${local.name}-monthly"
  budget_type  = "COST"
  limit_amount = tostring(var.budget_limit_usd)
  limit_unit   = "USD"
  time_unit    = "MONTHLY"
  metrics      = ["UnblendedCost"]

  filter_expression {
    tags {
      key    = "Project"
      values = [var.name_prefix]
    }
  }

  dynamic "notification" {
    for_each = toset([80, 100])
    content {
      comparison_operator        = "GREATER_THAN"
      threshold                  = notification.value
      threshold_type             = "PERCENTAGE"
      notification_type          = "ACTUAL"
      subscriber_email_addresses = var.budget_notification_emails
    }
  }

  lifecycle {
    precondition {
      condition     = length(var.budget_notification_emails) > 0
      error_message = "budget_notification_emails must list at least one address when budget_limit_usd is set."
    }
  }
}
