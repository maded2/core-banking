/**
 * Back Office RBAC Policy — single source of truth shared by the BFF proxy
 * and exposed to the Web SPA via `/api/auth/session` (`permissions`).
 */

export const ROLE_PERMISSIONS = {
  ops_agent: {
    label: "Operations Agent (Maker)",
    tabs: ["accounts", "payments"],
    actions: {
      account_freeze: true,
      account_unfreeze: false,
      hold_release: false,
      payment_recall: false,
      batch_submit: true,
      schedule_manage: true,
      aml_override: false,
      fraud_settings_write: false,
      audit_export: false,
      integrity_verify: false,
      change_approve: false,
      migration_admin: false,
    },
  },
  ops_approver: {
    label: "Operations Approver (Checker)",
    tabs: ["accounts", "payments", "aml", "audit"],
    actions: {
      account_freeze: true,
      account_unfreeze: true,
      hold_release: true,
      payment_recall: true,
      batch_submit: true,
      schedule_manage: true,
      aml_override: true,
      fraud_settings_write: true,
      audit_export: false,
      integrity_verify: true,
      change_approve: true,
      migration_admin: false,
    },
  },
  aml_analyst: {
    label: "AML & Sanctions Analyst",
    tabs: ["accounts", "payments", "aml", "audit"],
    actions: {
      account_freeze: true,
      account_unfreeze: true,
      hold_release: true,
      payment_recall: false,
      batch_submit: false,
      schedule_manage: false,
      aml_override: true,
      fraud_settings_write: true,
      audit_export: false,
      integrity_verify: false,
      change_approve: false,
      migration_admin: false,
    },
  },
  fraud_analyst: {
    label: "Fraud Operations Analyst",
    tabs: ["accounts", "payments", "aml", "audit"],
    actions: {
      account_freeze: true,
      account_unfreeze: true,
      hold_release: true,
      payment_recall: false,
      batch_submit: false,
      schedule_manage: false,
      aml_override: false,
      fraud_settings_write: true,
      audit_export: false,
      integrity_verify: false,
      change_approve: false,
      migration_admin: false,
    },
  },
  reconciliation_analyst: {
    label: "Reconciliation & Treasury Analyst",
    tabs: ["accounts", "payments"],
    actions: {
      account_freeze: false,
      account_unfreeze: false,
      hold_release: false,
      payment_recall: false,
      batch_submit: false,
      schedule_manage: false,
      aml_override: false,
      fraud_settings_write: false,
      audit_export: false,
      integrity_verify: false,
      change_approve: false,
      migration_admin: false,
    },
  },
  compliance_officer: {
    label: "Compliance Officer / MLRO",
    tabs: ["accounts", "payments", "aml", "audit"],
    actions: {
      account_freeze: true,
      account_unfreeze: false,
      hold_release: false,
      payment_recall: false,
      batch_submit: false,
      schedule_manage: false,
      aml_override: true,
      fraud_settings_write: true,
      audit_export: true,
      integrity_verify: true,
      change_approve: true,
      migration_admin: false,
    },
  },
  auditor: {
    label: "Auditor (Read-Only)",
    tabs: ["accounts", "payments", "aml", "audit"],
    actions: {
      account_freeze: false,
      account_unfreeze: false,
      hold_release: false,
      payment_recall: false,
      batch_submit: false,
      schedule_manage: false,
      aml_override: false,
      fraud_settings_write: false,
      audit_export: true,
      integrity_verify: true,
      change_approve: false,
      migration_admin: false,
    },
  },
  migration_admin: {
    label: "Migration Cut-Over Admin",
    tabs: ["accounts", "migration"],
    actions: {
      account_freeze: false,
      account_unfreeze: false,
      hold_release: false,
      payment_recall: false,
      batch_submit: false,
      schedule_manage: false,
      aml_override: false,
      fraud_settings_write: false,
      audit_export: false,
      integrity_verify: false,
      change_approve: false,
      migration_admin: true,
    },
  },
  platform_admin: {
    label: "Platform Administrator",
    tabs: ["accounts", "payments", "aml", "audit", "migration"],
    actions: {
      account_freeze: true,
      account_unfreeze: true,
      hold_release: true,
      payment_recall: true,
      batch_submit: true,
      schedule_manage: true,
      aml_override: true,
      fraud_settings_write: true,
      audit_export: true,
      integrity_verify: true,
      change_approve: true,
      migration_admin: true,
    },
  },
};

export const ALLOWED_ROLES = new Set(Object.keys(ROLE_PERMISSIONS));

const ROUTE_RULES = [
  // AML / Screening
  { method: "POST", re: /^\/v1\/aml\/screening-decisions\/[^/]+\/override$/, roles: ["ops_approver", "aml_analyst", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/aml\//, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "auditor", "platform_admin"] },
  // Fraud
  { method: "PUT", re: /^\/v1\/fraud\/settings\//, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/fraud\//, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "auditor", "platform_admin"] },
  // Audit & Governance
  { method: "GET", re: /^\/v1\/audit-trail\/export$/, roles: ["auditor", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/audit-trail$/, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "auditor", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/integrity\/verify$/, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "auditor", "platform_admin"] },
  { method: "POST", re: /^\/v1\/change-authority\/requests\/[^/]+\/approve$/, roles: ["ops_approver", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/change-authority\//, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "auditor", "platform_admin"] },
  // Account freeze/unfreeze/holds
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/freeze$/, roles: ["ops_agent", "ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/unfreeze$/, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/holds\/[^/]+\/release$/, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "platform_admin"] },
  // Payment ops
  { method: "POST", re: /^\/v1\/payments\/[^/]+\/recall$/, roles: ["ops_approver", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/batches$/, roles: ["ops_agent", "ops_approver", "platform_admin"] },
  { method: "PATCH", re: /^\/v1\/schedules\/[^/]+$/, roles: ["ops_agent", "ops_approver", "platform_admin"] },
  // Migration
  { method: "POST", re: /^\/v1\/migration\//, roles: ["migration_admin", "platform_admin"] },
];

/**
 * Returns `true` when `role` is allowed to invoke `method backendPath`.
 * Routes not listed above fall through to `corebank-backend` RBAC guards.
 */
export function isRoleAllowedForRoute(role, method, backendPath) {
  const m = method.toUpperCase();
  const rule = ROUTE_RULES.find((r) => r.method === m && r.re.test(backendPath));
  if (!rule) return true;
  return rule.roles.includes(role);
}
