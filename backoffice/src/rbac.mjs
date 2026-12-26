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
      dead_letter_resolve: false,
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
      dead_letter_resolve: true,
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
      dead_letter_resolve: false,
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
      dead_letter_resolve: false,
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
      dead_letter_resolve: false,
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
      dead_letter_resolve: false,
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
      dead_letter_resolve: false,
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
      dead_letter_resolve: false,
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
      dead_letter_resolve: true,
      migration_admin: true,
    },
  },
};

export const ALLOWED_ROLES = new Set(Object.keys(ROLE_PERMISSIONS));

const ALL_BACKOFFICE_ROLES = [...ALLOWED_ROLES];
const PAYMENT_READ_ROLES = [
  "ops_agent",
  "ops_approver",
  "aml_analyst",
  "fraud_analyst",
  "reconciliation_analyst",
  "compliance_officer",
  "auditor",
  "platform_admin",
];
const AUDIT_READ_ROLES = [
  "ops_approver",
  "aml_analyst",
  "fraud_analyst",
  "compliance_officer",
  "auditor",
  "platform_admin",
];
const INTEGRITY_VERIFY_ROLES = [
  "ops_approver",
  "compliance_officer",
  "auditor",
  "platform_admin",
];

const ROUTE_RULES = [
  // Account reads (all 9 back-office roles)
  { method: "GET", re: /^\/v1\/accounts$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/movements$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/holds$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/freezes$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/balances\/[^/]+$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/statements$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/beneficiaries$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/batches$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/schedules$/, roles: ALL_BACKOFFICE_ROLES },
  { method: "GET", re: /^\/v1\/accounts\/[^/]+\/audit-trail$/, roles: AUDIT_READ_ROLES },
  // Payments, reconciliation, treasury, disputes, reimbursement reads
  { method: "GET", re: /^\/v1\/payments$/, roles: PAYMENT_READ_ROLES },
  { method: "GET", re: /^\/v1\/payments\/[^/]+$/, roles: PAYMENT_READ_ROLES },
  { method: "GET", re: /^\/v1\/batches\/[^/]+$/, roles: PAYMENT_READ_ROLES },
  { method: "GET", re: /^\/v1\/reconciliation\/breaks$/, roles: PAYMENT_READ_ROLES },
  { method: "GET", re: /^\/v1\/funding\/positions$/, roles: PAYMENT_READ_ROLES },
  { method: "GET", re: /^\/v1\/disputes$/, roles: PAYMENT_READ_ROLES },
  { method: "GET", re: /^\/v1\/reimbursement\/claims$/, roles: PAYMENT_READ_ROLES },
  // AML / Screening
  { method: "POST", re: /^\/v1\/aml\/screening-decisions\/[^/]+\/override$/, roles: ["ops_approver", "aml_analyst", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/aml\//, roles: AUDIT_READ_ROLES },
  // Fraud
  { method: "PUT", re: /^\/v1\/fraud\/settings\//, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/fraud\//, roles: AUDIT_READ_ROLES },
  // Audit & Governance
  { method: "GET", re: /^\/v1\/audit-trail\/export$/, roles: ["auditor", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/audit-trail$/, roles: AUDIT_READ_ROLES },
  { method: "GET", re: /^\/v1\/ops\/dead-letters$/, roles: AUDIT_READ_ROLES },
  { method: "POST", re: /^\/v1\/ops\/dead-letters\/[^/]+\/resolve$/, roles: ["ops_approver", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/integrity\/verify$/, roles: INTEGRITY_VERIFY_ROLES },
  { method: "POST", re: /^\/v1\/change-authority\/requests\/[^/]+\/approve$/, roles: ["ops_approver", "compliance_officer", "platform_admin"] },
  { method: "GET", re: /^\/v1\/change-authority\//, roles: AUDIT_READ_ROLES },
  // Account freeze/unfreeze/holds/close
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/freeze$/, roles: ["ops_agent", "ops_approver", "aml_analyst", "fraud_analyst", "compliance_officer", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/unfreeze$/, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/holds\/[^/]+\/release$/, roles: ["ops_approver", "aml_analyst", "fraud_analyst", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/close$/, roles: ["ops_agent", "ops_approver", "platform_admin"] },
  // Payment ops
  { method: "POST", re: /^\/v1\/payments\/[^/]+\/recall$/, roles: ["ops_approver", "platform_admin"] },
  { method: "POST", re: /^\/v1\/accounts\/[^/]+\/batches$/, roles: ["ops_agent", "ops_approver", "platform_admin"] },
  { method: "PATCH", re: /^\/v1\/schedules\/[^/]+$/, roles: ["ops_agent", "ops_approver", "platform_admin"] },
  // Migration
  { method: "POST", re: /^\/v1\/migration\//, roles: ["migration_admin", "platform_admin"] },
];

/**
 * SEC-01: Fail-closed route authorization. Returns `true` ONLY when `method backendPath`
 * matches an explicit Back Office allowlist rule containing `role`.
 */
export function isRoleAllowedForRoute(role, method, backendPath) {
  const m = method.toUpperCase();
  const rule = ROUTE_RULES.find((r) => r.method === m && r.re.test(backendPath));
  if (!rule) return false;
  return rule.roles.includes(role);
}
