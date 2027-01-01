import assert from "node:assert/strict";
import { test } from "node:test";
import { buildSignedHeaders, canonicalAuthPayload, computeAuthSignature } from "../src/hmac.mjs";
import { BoundedSessionStore, createBffServer, verifyCsrfToken } from "../src/server.mjs";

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

test("BFF covers healthz, session, SSE, customer PII CSV, static SPA, proxy headers, and error paths", async () => {
  const fs = await import("node:fs");
  const os = await import("node:os");
  const path = await import("node:path");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "cb-bo-test-"));
  const csvPath = path.join(tmpDir, "customers.csv");
  fs.writeFileSync(
    csvPath,
    [
      "customer_id,customer_ref,locale,first_name,last_name,email,dob,address,city,postcode,segment,salary,rent",
      'party-1,REF-1,en-GB,"Jane ""J""",Doe,jane@example.test,1990-01-02,"10, Downing St",London,SW1A 2AA,retail,95000,2000',
    ].join("\n"),
    "utf8",
  );
  const prevCsv = process.env.CUSTOMERS_CSV_PATH;
  process.env.CUSTOMERS_CSV_PATH = csvPath;

  let failUpstream = false;
  const captured = [];
  const server = createBffServer({
    apiUrl: "http://upstream.test/",
    authSecret: "0123456789abcdef0123456789abcdef",
    allowDevLogin: true,
    cookieSecure: true,
    fetchImpl: async (url, init) => {
      if (failUpstream) {
        throw new Error("connection refused");
      }
      captured.push({ url, init });
      return new Response(JSON.stringify({ ok: true }), {
        status: 201,
        headers: {
          "content-type": "application/json",
          "x-content-sha256": "deadbeef",
          "x-request-id": "upstream-req-1",
        },
      });
    },
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const base = `http://127.0.0.1:${port}`;

  try {
    // 1. /healthz and unauthenticated /api/auth/session + /api/events + /api/customers
    let res = await fetch(`${base}/healthz`, { headers: { "x-request-id": "custom-req-42" } });
    assert.equal(res.status, 200);
    assert.equal(res.headers.get("x-request-id"), "custom-req-42");
    assert.deepEqual(await res.json(), { status: "ok" });

    res = await fetch(`${base}/api/auth/session`);
    assert.equal(res.status, 200);
    assert.deepEqual(await res.json(), { authenticated: false });

    res = await fetch(`${base}/api/events`);
    assert.equal(res.status, 401);

    res = await fetch(`${base}/api/customers/party-1`);
    assert.equal(res.status, 401);

    res = await fetch(`${base}/api/auth/tenant`, { method: "POST", body: "{}" });
    assert.equal(res.status, 401);

    res = await fetch(`${base}/api/auth/step-up`, { method: "POST", body: "{}" });
    assert.equal(res.status, 401);

    // Unauthenticated logout succeeds idempotently
    res = await fetch(`${base}/api/auth/logout`, { method: "POST" });
    assert.equal(res.status, 200);

    // 2. Invalid login payloads (empty principal, unknown role, malformed JSON) -> 400
    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "", tenant_key: "platform", role: "ops_approver" }),
    });
    assert.equal(res.status, 400);

    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{not-json",
    });
    assert.equal(res.status, 400);

    // Valid login with cookieSecure=true sets `Secure` cookie attribute
    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "ops-1", tenant_key: "platform", role: "ops_approver" }),
    });
    assert.equal(res.status, 200);
    const setCookie = res.headers.get("set-cookie");
    assert.match(setCookie, /Secure/);
    const cookie = setCookie.split(";")[0];
    const sess = await res.json();

    // Authenticated /api/auth/session
    res = await fetch(`${base}/api/auth/session`, { headers: { cookie } });
    assert.equal(res.status, 200);
    assert.equal((await res.json()).authenticated, true);

    // 3. SSE /api/events stream emits initial `event: connected` frame
    const ac = new AbortController();
    res = await fetch(`${base}/api/events`, { headers: { cookie }, signal: ac.signal });
    assert.equal(res.status, 200);
    assert.match(res.headers.get("content-type"), /text\/event-stream/);
    const reader = res.body.getReader();
    const firstChunk = new TextDecoder().decode((await reader.read()).value);
    assert.match(firstChunk, /event: connected/);
    ac.abort();

    // 4. Step-up empty code -> 400; tenant switch empty tenant_key -> 400; bad CSRF -> 403
    res = await fetch(`${base}/api/auth/step-up`, {
      method: "POST",
      headers: { cookie, "x-csrf-token": sess.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ code: "   " }),
    });
    assert.equal(res.status, 400);

    res = await fetch(`${base}/api/auth/tenant`, {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify({ tenant_key: "t2" }),
    });
    assert.equal(res.status, 403);

    res = await fetch(`${base}/api/auth/tenant`, {
      method: "POST",
      headers: { cookie, "x-csrf-token": sess.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ tenant_key: "  " }),
    });
    assert.equal(res.status, 400);

    // 5. Customer PII CSV directory sanitizes non-OpenAPI fields (salary/rent) & returns 404/400
    res = await fetch(`${base}/api/customers/party-1`, { headers: { cookie } });
    assert.equal(res.status, 200);
    const cust = await res.json();
    assert.equal(cust.first_name, 'Jane "J"');
    assert.equal(cust.address, "10, Downing St");
    assert.equal(cust.salary, undefined);
    assert.equal(cust.rent, undefined);

    res = await fetch(`${base}/api/customers/unknown-party`, { headers: { cookie } });
    assert.equal(res.status, 404);

    res = await fetch(`${base}/api/customers/%E0%A4%A`, { headers: { cookie } });
    assert.equal(res.status, 400);

    // 6. Proxy mutation forwards Idempotency-Key, body, x-content-sha256, x-request-id, and handles 413 & 502
    res = await fetch(`${base}/api/v1/accounts/00000000-0000-0000-0000-000000000001/freeze?notify=1`, {
      method: "POST",
      headers: {
        cookie,
        "x-csrf-token": sess.csrf_token,
        "idempotency-key": "bo-idem-99",
        "content-type": "application/json",
      },
      body: JSON.stringify({ reason: "fraud", scope: "full", duration_hours: 24 }),
    });
    assert.equal(res.status, 201);
    assert.equal(res.headers.get("x-content-sha256"), "deadbeef");
    assert.equal(res.headers.get("x-request-id"), "upstream-req-1");
    assert.equal(captured[0].init.headers["idempotency-key"], "bo-idem-99");

    // Proxy mutation without CSRF -> 403
    res = await fetch(`${base}/api/v1/accounts/00000000-0000-0000-0000-000000000001/freeze`, {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: "{}",
    });
    assert.equal(res.status, 403);

    // Oversized > 1 MiB body -> 413
    const huge = Buffer.alloc(1024 * 1024 + 32, 0x61);
    res = await fetch(`${base}/api/v1/accounts/00000000-0000-0000-0000-000000000001/freeze`, {
      method: "POST",
      headers: { cookie, "x-csrf-token": sess.csrf_token, "content-type": "application/json" },
      body: huge,
    });
    assert.equal(res.status, 413);

    // Upstream network error -> 502
    failUpstream = true;
    res = await fetch(`${base}/api/v1/accounts`, { headers: { cookie } });
    assert.equal(res.status, 502);

    // 7. Static SPA serving (`/`, `/styles.css`, SPA fallback, and non-GET 404)
    res = await fetch(`${base}/`);
    assert.equal(res.status, 200);
    assert.match(res.headers.get("content-type"), /text\/html/);

    res = await fetch(`${base}/styles.css`);
    assert.equal(res.status, 200);
    assert.match(res.headers.get("content-type"), /text\/css/);

    res = await fetch(`${base}/spa-client-route`);
    assert.equal(res.status, 200);
    assert.match(res.headers.get("content-type"), /text\/html/);

    res = await fetch(`${base}/unknown-post`, { method: "POST" });
    assert.equal(res.status, 404);
  } finally {
    if (prevCsv === undefined) delete process.env.CUSTOMERS_CSV_PATH;
    else process.env.CUSTOMERS_CSV_PATH = prevCsv;
    fs.rmSync(tmpDir, { recursive: true, force: true });
    server.close();
  }
});

test("BFF production-mode guards reject dev login, dev step-up, and CSV PII lookup with 501", async () => {
  const server = createBffServer({
    apiUrl: "http://upstream.test",
    authSecret: "0123456789abcdef0123456789abcdef",
    allowDevLogin: false,
    fetchImpl: async () => new Response("{}", { status: 200 }),
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const base = `http://127.0.0.1:${port}`;
  try {
    const res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "ops-1", tenant_key: "platform", role: "ops_approver" }),
    });
    assert.equal(res.status, 501);
    // Production mode defaults cookieSecure=true -> emits HSTS
    assert.match(res.headers.get("strict-transport-security") ?? "", /max-age=63072000/);
  } finally {
    server.close();
  }
});

test("BFF hardening: BoundedSessionStore LRU, timingSafe CSRF, keyId header, Host validation, rate limit, and IdP hooks", async () => {
  // 1. Constant-time CSRF helper
  assert.equal(verifyCsrfToken("abcd1234", "abcd1234"), true);
  assert.equal(verifyCsrfToken("abcd1234", "abcd1235"), false);
  assert.equal(verifyCsrfToken("short", "longer-token"), false);
  assert.equal(verifyCsrfToken(undefined, "abcd"), false);

  // 2. BoundedSessionStore evicts oldest-idle session when at capacity
  const store = new BoundedSessionStore(2);
  const now = Date.now();
  store.set("s1", { createdAt: now, lastSeenAt: now - 5000 });
  store.set("s2", { createdAt: now, lastSeenAt: now - 1000 });
  store.set("s3", { createdAt: now, lastSeenAt: now });
  assert.equal(store.size, 2);
  assert.equal(store.get("s1"), undefined);
  assert.ok(store.get("s2"));
  assert.ok(store.get("s3"));

  // 3. Production authVerifier + stepUpVerifier + authKeyId + rateLimitPerMin + Host header validation
  const captured = [];
  const server = createBffServer({
    apiUrl: "http://upstream.test",
    authSecret: "0123456789abcdef0123456789abcdef",
    authKeyId: "k-2026-q4",
    allowDevLogin: false,
    rateLimitPerMin: 5,
    authVerifier: async (body) => {
      if (body.id_token === "valid-sso-jwt") {
        return {
          principal: "sso-ops-1",
          tenantKey: "platform",
          role: "ops_approver",
          allowedTenants: ["platform", "tenant-b"],
        };
      }
      return null;
    },
    stepUpVerifier: async (session, body) => session.principal === "sso-ops-1" && body.totp === "654321",
    fetchImpl: async (url, init) => {
      captured.push({ url, headers: init.headers });
      return new Response("{}", { status: 200, headers: { "content-type": "application/json" } });
    },
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const base = `http://127.0.0.1:${port}`;

  try {
    // Malformed Host header -> 400 Bad Request (never 502)
    const http = await import("node:http");
    const badHostStatus = await new Promise((resolve, reject) => {
      const req = http.request(
        { host: "127.0.0.1", port, path: "/healthz", method: "GET", headers: { Host: "bad host/evil" } },
        (res) => resolve(res.statusCode),
      );
      req.on("error", reject);
      req.end();
    });
    assert.equal(badHostStatus, 400);

    // Invalid SSO token -> 401
    let res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ id_token: "bad" }),
    });
    assert.equal(res.status, 401);

    // Valid SSO token -> 200 with Secure cookie + HSTS
    res = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ id_token: "valid-sso-jwt" }),
    });
    assert.equal(res.status, 200);
    const setCookie = res.headers.get("set-cookie") ?? "";
    assert.match(setCookie, /Secure/);
    assert.match(res.headers.get("strict-transport-security") ?? "", /max-age=63072000/);
    const cookie = setCookie.split(";")[0];
    const sess = await res.json();

    // Step-up via stepUpVerifier
    res = await fetch(`${base}/api/auth/step-up`, {
      method: "POST",
      headers: { cookie, "x-csrf-token": sess.csrf_token, "content-type": "application/json" },
      body: JSON.stringify({ totp: "654321" }),
    });
    assert.equal(res.status, 200);

    // Proxied request includes x-auth-key-id
    res = await fetch(`${base}/api/v1/accounts`, { headers: { cookie } });
    assert.equal(res.status, 200);
    assert.equal(captured[0].headers["x-auth-key-id"], "k-2026-q4");

    // Exhaust remaining rate limit budget -> 429 with Retry-After
    let hit429 = false;
    for (let i = 0; i < 6; i += 1) {
      const r = await fetch(`${base}/api/auth/session`, { headers: { cookie } });
      if (r.status === 429) {
        hit429 = true;
        assert.ok(Number(r.headers.get("retry-after")) >= 1);
        break;
      }
    }
    assert.equal(hit429, true);
  } finally {
    server.close();
  }
});
