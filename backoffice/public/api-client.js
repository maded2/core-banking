/**
 * Typed Back Office API client matching `docs/back-office-openapi.yaml`.
 * All requests go through the BFF (`/api/v1/**`) so `AUTH_HMAC_SECRET` never
 * reaches the browser. Monetary amounts are returned and sent as decimal strings.
 *
 * @typedef {{ items: T[], next_cursor: string | null }} Page<T>
 * @template T
 */

function toQuery(params = {}) {
  const qs = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== null && v !== "") {
      qs.set(k, String(v));
    }
  }
  const s = qs.toString();
  return s ? `?${s}` : "";
}

/**
 * Create an API client bound to a request function `(path, options) => Promise<any>`.
 */
export function createBackOfficeClient(apiFetch) {
  return {
    // Accounts
    listAccounts: (params) => apiFetch(`/api/v1/accounts${toQuery(params)}`),
    getAccountDetail: (id) => apiFetch(`/api/v1/accounts/${id}`),
    listAccountMovements: (id, params) => apiFetch(`/api/v1/accounts/${id}/movements${toQuery(params)}`),
    listAccountHolds: (id, params) => apiFetch(`/api/v1/accounts/${id}/holds${toQuery(params)}`),
    listAccountFreezes: (id) => apiFetch(`/api/v1/accounts/${id}/freezes`),
    getBalance: (id, currency) => apiFetch(`/api/v1/accounts/${id}/balances/${currency}`),
    getStatement: (id, params) => apiFetch(`/api/v1/accounts/${id}/statements${toQuery(params)}`),
    openAccount: (payload) =>
      apiFetch("/api/v1/accounts", { method: "POST", idempotent: true, body: JSON.stringify(payload) }),
    recordDeposit: (id, payload) =>
      apiFetch(`/api/v1/accounts/${id}/deposits`, { method: "POST", idempotent: true, body: JSON.stringify(payload) }),
    executeTransfer: (payload) =>
      apiFetch("/api/v1/transfers", { method: "POST", idempotent: true, body: JSON.stringify(payload) }),
    freezeAccount: (id, payload) =>
      apiFetch(`/api/v1/accounts/${id}/freeze`, { method: "POST", idempotent: true, body: JSON.stringify(payload) }),
    unfreezeAccount: (id, reason) =>
      apiFetch(`/api/v1/accounts/${id}/unfreeze`, { method: "POST", body: JSON.stringify({ reason }) }),
    releaseHold: (accountId, holdId) =>
      apiFetch(`/api/v1/accounts/${accountId}/holds/${holdId}/release`, { method: "POST", idempotent: true }),

    // Payments, Batches, Schedules & Reconciliation
    listPayments: (params) => apiFetch(`/api/v1/payments${toQuery(params)}`),
    getPaymentStatus: (id) => apiFetch(`/api/v1/payments/${id}`),
    recallPayment: (id, reason) =>
      apiFetch(`/api/v1/payments/${id}/recall`, { method: "POST", body: JSON.stringify({ reason }) }),
    listAccountBatches: (id, params) => apiFetch(`/api/v1/accounts/${id}/batches${toQuery(params)}`),
    getBatchDetail: (id) => apiFetch(`/api/v1/batches/${id}`),
    listAccountSchedules: (id) => apiFetch(`/api/v1/accounts/${id}/schedules`),
    updateSchedule: (id, payload) =>
      apiFetch(`/api/v1/schedules/${id}`, { method: "PATCH", body: JSON.stringify(payload) }),
    listReconciliationBreaks: (params) => apiFetch(`/api/v1/reconciliation/breaks${toQuery(params)}`),
    listFundingPositions: () => apiFetch("/api/v1/funding/positions"),

    // AML & Fraud Controls
    listScreeningDecisions: (params) => apiFetch(`/api/v1/aml/screening-decisions${toQuery(params)}`),
    overrideScreeningBlock: (id, reason) =>
      apiFetch(`/api/v1/aml/screening-decisions/${id}/override`, {
        method: "POST",
        body: JSON.stringify({ reason }),
      }),
    listFraudHolds: (params) => apiFetch(`/api/v1/fraud/holds${toQuery(params)}`),
    listFraudFreezes: (params) => apiFetch(`/api/v1/fraud/freezes${toQuery(params)}`),
    getFraudSettings: () => apiFetch("/api/v1/fraud/settings"),
    updateFraudSetting: (setting, value) =>
      apiFetch(`/api/v1/fraud/settings/${encodeURIComponent(setting)}`, {
        method: "PUT",
        body: JSON.stringify({ value }),
      }),

    // Audit, Integrity & Governance
    searchAuditTrail: (params) => apiFetch(`/api/v1/audit-trail${toQuery(params)}`),
    exportAuditTrail: (params) => apiFetch(`/api/v1/audit-trail/export${toQuery(params)}`),
    verifyAccountIntegrity: (id, currency) =>
      apiFetch(`/api/v1/accounts/${id}/integrity/verify`, {
        method: "POST",
        body: JSON.stringify({ currency }),
      }),
    listChangeRequests: (params) => apiFetch(`/api/v1/change-authority/requests${toQuery(params)}`),
    approveChangeRequest: (id) =>
      apiFetch(`/api/v1/change-authority/requests/${id}/approve`, { method: "POST" }),

    // Disputes & Reimbursement
    listDisputes: (params) => apiFetch(`/api/v1/disputes${toQuery(params)}`),
    listReimbursementClaims: (params) => apiFetch(`/api/v1/reimbursement/claims${toQuery(params)}`),
  };
}
