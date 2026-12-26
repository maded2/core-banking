import assert from "node:assert/strict";
import { test } from "node:test";
import { buildSignedHeaders, canonicalAuthPayload, computeAuthSignature } from "../src/hmac.mjs";
import { createBffServer } from "../src/server.mjs";

test("canonicalAuthPayload prevents field boundary ambiguity", () => {
  const secret = "0123456789abcdef0123456789abcdef";
  const s1 = computeAuthSignature(secret, {
    principal: "ab",
    tenantKey: "c",
    role: "auditor",
    stepUp: false,
    timestamp: 1,
    nonce: "n1",
    method: "GET",
    pathAndQuery: "/v1/accounts",
    idempotencyKey: "",
    body: Buffer.alloc(0),
  });
  const s2 = computeAuthSignature(secret, {
    principal: "a",
    tenantKey: "bc",
    role: "auditor",
    stepUp: false,
    timestamp: 1,
    nonce: "n1",
    method: "GET",
    pathAndQuery: "/v1/accounts",
    idempotencyKey: "",
    body: Buffer.alloc(0),
  });
  assert.notEqual(s1, s2);
  assert.ok(canonicalAuthPayload({
    principal: "u",
    tenantKey: "t",
    role: "auditor",
    stepUp: true,
    timestamp: 100,
    nonce: "abc",
    method: "POST",
    pathAndQuery: "/v1/accounts",
    idempotencyKey: "k1",
    body: Buffer.from("{}"),
  }).length > 80);
});

test("BFF enforces session cookie, CSRF, step-up MFA, and signs proxied requests", async () => {
  const captured = [];
  const server = createBffServer({
    apiUrl: "http://upstream.test",
    authSecret: "0123456789abcdef0123456789abcdef",
    allowDevLogin: true,
    fetchImpl: async (url, init) => {
      captured.push({ url, headers: init.headers, method: init.method });
      return new Response(JSON.stringify({ items: [], next_cursor: null }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    },
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const base = `http://127.0.0.1:${port}`;

  try {
    // Unauthenticated proxy -> 401
    let res = await fetch(`${base}/api/v1/accounts`);
    assert.equal(res.status, 401);

    // Login sets HttpOnly SameSite=Strict cookie
    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        principal: "aml-1",
        tenant_key: "platform",
        role: "aml_analyst",
      }),
    });
    assert.equal(res.status, 200);
    const cookie = res.headers.get("set-cookie");
    assert.match(cookie, /HttpOnly/);
    assert.match(cookie, /SameSite=Strict/);
    const session = await res.json();
    const cookieHeader = cookie.split(";")[0];

    // Mutation without CSRF token -> 403
    res = await fetch(`${base}/api/auth/step-up`, {
      method: "POST",
      headers: { cookie: cookieHeader, "content-type": "application/json" },
      body: JSON.stringify({ code: "123456" }),
    });
    assert.equal(res.status, 403);

    // Step-up with CSRF -> 200
    res = await fetch(`${base}/api/auth/step-up`, {
      method: "POST",
      headers: {
        cookie: cookieHeader,
        "x-csrf-token": session.csrf_token,
        "content-type": "application/json",
      },
      body: JSON.stringify({ code: "123456" }),
    });
    assert.equal(res.status, 200);

    // Proxied request carries signed headers + x-step-up: verified
    res = await fetch(`${base}/api/v1/aml/screening-decisions`, {
      headers: { cookie: cookieHeader },
    });
    assert.equal(res.status, 200);
    assert.equal(captured.length, 1);
    assert.equal(captured[0].url, "http://upstream.test/v1/aml/screening-decisions");
    assert.equal(captured[0].headers["x-principal"], "aml-1");
    assert.equal(captured[0].headers["x-tenant-key"], "platform");
    assert.equal(captured[0].headers["x-role"], "aml_analyst");
    assert.equal(captured[0].headers["x-step-up"], "verified");
    assert.match(captured[0].headers["x-auth-signature"], /^[0-9a-f]{64}$/);

    // Sanity check buildSignedHeaders omits step-up when false
    const hdrs = buildSignedHeaders({
      secret: "0123456789abcdef0123456789abcdef",
      principal: "p",
      tenantKey: "t",
      role: "auditor",
      stepUp: false,
      method: "GET",
      pathAndQuery: "/v1/audit-trail",
    });
    assert.equal(hdrs["x-step-up"], undefined);
  } finally {
    server.close();
  }
});

test("BFF enforces RBAC per route and exposes role permissions in session", async () => {
  const server = createBffServer({
    apiUrl: "http://upstream.test",
    authSecret: "0123456789abcdef0123456789abcdef",
    allowDevLogin: true,
    fetchImpl: async () =>
      new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { "content-type": "application/json" },
      }),
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const base = `http://127.0.0.1:${port}`;

  try {
    // Login as read-only auditor
    let res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "aud-1", tenant_key: "platform", role: "auditor" }),
    });
    const audCookie = res.headers.get("set-cookie").split(";")[0];
    const audSession = await res.json();
    assert.equal(audSession.permissions.actions.audit_export, true);
    assert.equal(audSession.permissions.actions.aml_override, false);

    // Auditor blocked from AML override at BFF layer (403 before upstream)
    res = await fetch(`${base}/api/v1/aml/screening-decisions/00000000-0000-0000-0000-000000000001/override`, {
      method: "POST",
      headers: { cookie: audCookie, "x-csrf-token": audSession.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ reason: "nope" }),
    });
    assert.equal(res.status, 403);

    // Login as fraud_analyst — allowed fraud settings write, blocked from AML override
    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "fr-1", tenant_key: "platform", role: "fraud_analyst" }),
    });
    const frCookie = res.headers.get("set-cookie").split(";")[0];
    const frSession = await res.json();
    assert.equal(frSession.permissions.actions.fraud_settings_write, true);
    assert.equal(frSession.permissions.actions.aml_override, false);

    res = await fetch(`${base}/api/v1/aml/screening-decisions/00000000-0000-0000-0000-000000000001/override`, {
      method: "POST",
      headers: { cookie: frCookie, "x-csrf-token": frSession.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ reason: "nope" }),
    });
    assert.equal(res.status, 403);

    // Login as reconciliation_analyst — allowed recon breaks, blocked from audit trail
    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "rec-1", tenant_key: "platform", role: "reconciliation_analyst" }),
    });
    const recCookie = res.headers.get("set-cookie").split(";")[0];
    const recSession = await res.json();
    assert.deepEqual(recSession.permissions.tabs, ["accounts", "payments"]);

    res = await fetch(`${base}/api/v1/reconciliation/breaks`, { headers: { cookie: recCookie } });
    assert.equal(res.status, 200);
    res = await fetch(`${base}/api/v1/audit-trail`, { headers: { cookie: recCookie } });
    assert.equal(res.status, 403);

    // SEC-01: fail-closed RBAC blocks auditor from unlisted/money-movement routes (e.g., /v1/transfers)
    res = await fetch(`${base}/api/v1/transfers`, {
      method: "POST",
      headers: { cookie: audCookie, "x-csrf-token": audSession.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({}),
    });
    assert.equal(res.status, 403);

    // SEC-01: fraud_analyst blocked from integrity verify (aligned with ROLE_PERMISSIONS)
    res = await fetch(`${base}/api/v1/accounts/00000000-0000-0000-0000-000000000001/integrity/verify`, {
      method: "POST",
      headers: { cookie: frCookie, "x-csrf-token": frSession.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ currency: "GBP" }),
    });
    assert.equal(res.status, 403);

    // DOM-03 / DOM-11: dead-letter queue RBAC (auditor can read, blocked from resolving;
    // ops_approver can read & resolve; reconciliation_analyst blocked from both).
    res = await fetch(`${base}/api/v1/ops/dead-letters`, { headers: { cookie: audCookie } });
    assert.equal(res.status, 200);
    res = await fetch(`${base}/api/v1/ops/dead-letters/00000000-0000-0000-0000-000000000001/resolve`, {
      method: "POST",
      headers: { cookie: audCookie, "x-csrf-token": audSession.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ action: "resolve" }),
    });
    assert.equal(res.status, 403);
    res = await fetch(`${base}/api/v1/ops/dead-letters`, { headers: { cookie: recCookie } });
    assert.equal(res.status, 403);

    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "app-1", tenant_key: "platform", role: "ops_approver" }),
    });
    const appCookie = res.headers.get("set-cookie").split(";")[0];
    const appSession = await res.json();
    assert.equal(appSession.permissions.actions.dead_letter_resolve, true);
    res = await fetch(`${base}/api/v1/ops/dead-letters/00000000-0000-0000-0000-000000000001/resolve`, {
      method: "POST",
      headers: { cookie: appCookie, "x-csrf-token": appSession.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ action: "acknowledge" }),
    });
    assert.equal(res.status, 200);

    // SEC-07: logout requires CSRF token when session is active
    res = await fetch(`${base}/api/auth/logout`, {
      method: "POST",
      headers: { cookie: audCookie },
    });
    assert.equal(res.status, 403);
    res = await fetch(`${base}/api/auth/logout`, {
      method: "POST",
      headers: { cookie: audCookie, "x-csrf-token": audSession.csrf_token },
    });
    assert.equal(res.status, 200);
  } finally {
    server.close();
  }
});

test("BFF fails closed in production mode (missing secret, step-up, tenant switch allowlist)", async () => {
  // SEC-07: refuses to start when allowDevLogin=false and secret < 32 bytes
  assert.throws(
    () => createBffServer({ allowDevLogin: false, authSecret: "too-short" }),
    /AUTH_HMAC_SECRET/,
  );

  // SEC-06: tenant switch respects explicit allowedTenants
  const server = createBffServer({
    apiUrl: "http://upstream.test",
    authSecret: "0123456789abcdef0123456789abcdef",
    allowDevLogin: true,
    allowedTenants: ["platform", "tenant-a"],
    fetchImpl: async () => new Response("{}", { status: 200 }),
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const base = `http://127.0.0.1:${port}`;
  try {
    let res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "ops-1", tenant_key: "platform", role: "ops_approver" }),
    });
    const cookie = res.headers.get("set-cookie").split(";")[0];
    const session = await res.json();

    // Allowed tenant succeeds
    res = await fetch(`${base}/api/auth/tenant`, {
      method: "POST",
      headers: { cookie, "x-csrf-token": session.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ tenant_key: "tenant-a" }),
    });
    assert.equal(res.status, 200);

    // Unauthorized tenant rejected with 403
    res = await fetch(`${base}/api/auth/tenant`, {
      method: "POST",
      headers: { cookie, "x-csrf-token": session.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ tenant_key: "tenant-secret" }),
    });
    assert.equal(res.status, 403);
  } finally {
    server.close();
  }
});
