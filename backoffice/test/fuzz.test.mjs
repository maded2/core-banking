import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { buildSignedHeaders, canonicalAuthPayload, computeAuthSignature } from "../src/hmac.mjs";
import { ALLOWED_ROLES, ROLE_PERMISSIONS, isRoleAllowedForRoute } from "../src/rbac.mjs";
import {
  createBffServer,
  loadCustomerDirectory,
  parseCookies,
  parseCsvLine,
} from "../src/server.mjs";

function makePrng(seed = 0x12345678) {
  let s = seed >>> 0;
  return {
    nextU32() {
      s ^= s << 13;
      s ^= s >>> 17;
      s ^= s << 5;
      s >>>= 0;
      return s;
    },
    int(max) {
      return this.nextU32() % max;
    },
    pick(arr) {
      return arr[this.int(arr.length)];
    },
    fuzzString(maxLen = 40) {
      const alphabet = [
        "a", "Z", "0", "9", ",", '"', ";", "=", "|", "\n", "\r", "\t", " ",
        "/", "\\", "..", "%", "%E0%A4%A", "%2e%2e%2f", "\x00", "€", "🏦",
        "__proto__", "constructor", "toString",
      ];
      const len = this.int(maxLen + 1);
      let out = "";
      for (let i = 0; i < len; i += 1) {
        out += this.pick(alphabet);
      }
      return out;
    },
  };
}

test("fuzz parseCsvLine and loadCustomerDirectory preserve quoted fields and never throw", () => {
  const rng = makePrng(0xc0ffee01);

  for (let i = 0; i < 400; i += 1) {
    // 1. Arbitrary raw CSV lines never throw and always return a non-empty array of strings.
    const raw = rng.fuzzString(64);
    const cols = parseCsvLine(raw);
    assert.ok(Array.isArray(cols) && cols.length >= 1);

    // 2. Round-trip property for clean trimmed fields without raw CR/LF:
    //    RFC 4180 quote-escaping must decode back to exact trimmed values.
    const count = 1 + rng.int(10);
    const fields = [];
    for (let j = 0; j < count; j += 1) {
      const f = rng
        .fuzzString(16)
        .replace(/[\r\n]/g, "")
        .trim();
      fields.push(f);
    }
    const encoded = fields
      .map((f) => (f.includes(",") || f.includes('"') ? `"${f.replace(/"/g, '""')}"` : f))
      .join(",");
    assert.deepEqual(parseCsvLine(encoded), fields);
  }

  // Non-existent or header-only CSV files fail closed to an empty Map.
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "cb-csv-fuzz-"));
  try {
    assert.equal(loadCustomerDirectory(path.join(tmpDir, "missing.csv")).size, 0);
    const headerOnly = path.join(tmpDir, "empty.csv");
    fs.writeFileSync(headerOnly, "customer_id,first_name\n", "utf8");
    assert.equal(loadCustomerDirectory(headerOnly).size, 0);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("fuzz parseCookies handles malformed percent-encoding and prototype keys safely", () => {
  const rng = makePrng(0xbadc0de2);

  // Malformed `%E0%A4%A` alongside valid session cookie must never throw URIError
  // and must preserve the valid session cookie.
  const parsedFixed = parseCookies(
    "broken=%E0%A4%A; __proto__=polluted; constructor=bad; cb_bo_session=sid-123",
  );
  assert.equal(parsedFixed.cb_bo_session, "sid-123");
  assert.equal(parsedFixed.broken, "%E0%A4%A");
  assert.equal(Object.getPrototypeOf(parsedFixed), null);
  assert.equal(({}).polluted, undefined);

  for (let i = 0; i < 400; i += 1) {
    const header = rng.fuzzString(80);
    const cookies = parseCookies(header);
    assert.equal(Object.getPrototypeOf(cookies), null);
  }
});

test("fuzz canonicalAuthPayload and computeAuthSignature resist boundary collisions", () => {
  const rng = makePrng(0x51a7beef);
  const secret = "0123456789abcdef0123456789abcdef";

  for (let i = 0; i < 300; i += 1) {
    const base = {
      principal: rng.fuzzString(20),
      tenantKey: rng.fuzzString(20),
      role: rng.fuzzString(16),
      stepUp: rng.int(2) === 1,
      timestamp: rng.nextU32(),
      nonce: rng.fuzzString(24),
      method: rng.pick(["GET", "POST", "PUT", "PATCH", "DELETE"]),
      pathAndQuery: `/v1/${rng.fuzzString(24)}`,
      idempotencyKey: rng.fuzzString(20),
      body: Buffer.from(rng.fuzzString(32), "utf8"),
    };

    const sigBase = computeAuthSignature(secret, base);
    assert.match(sigBase, /^[0-9a-f]{64}$/);

    // Shifting a character across adjacent fields (`principal` -> `tenantKey`) must never collide.
    const ch = rng.pick(["|", "a", "\x00", "€"]);
    const left = computeAuthSignature(secret, {
      ...base,
      principal: base.principal + ch,
    });
    const right = computeAuthSignature(secret, {
      ...base,
      tenantKey: ch + base.tenantKey,
    });
    assert.notEqual(left, right);

    // Flipping stepUp or appending a byte to body must always produce a distinct HMAC.
    assert.notEqual(
      sigBase,
      computeAuthSignature(secret, { ...base, stepUp: !base.stepUp }),
    );
    assert.notEqual(
      sigBase,
      computeAuthSignature(secret, {
        ...base,
        body: Buffer.concat([base.body, Buffer.from([0xff])]),
      }),
    );

    const unsignedHdrs = buildSignedHeaders({ ...base, secret: "" });
    assert.equal(unsignedHdrs["x-auth-signature"], undefined);
    assert.ok(canonicalAuthPayload({ ...base, body: "string-body" }).length > 80);
  }
});

test("fuzz RBAC route matcher is strictly fail-closed on unknown roles, methods, and paths", () => {
  const rng = makePrng(0x99887766);
  const allRoles = [...ALLOWED_ROLES];
  const methods = ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "TRACE"];

  // Customer/unlisted routes must NEVER be reachable by any Back Office role.
  const forbiddenBackendRoutes = [
    ["POST", "/v1/transfers"],
    ["POST", "/v1/tenants"],
    ["POST", "/v1/accounts"],
    ["POST", "/v1/accounts/123/deposits"],
    ["POST", "/v1/accounts/123/payments"],
    ["POST", "/v1/conversions/execute"],
    ["POST", "/v1/limits"],
    ["POST", "/v1/fees/policies"],
  ];
  for (const role of allRoles) {
    assert.ok(ROLE_PERMISSIONS[role]);
    for (const [m, p] of forbiddenBackendRoutes) {
      assert.equal(
        isRoleAllowedForRoute(role, m, p),
        false,
        `role ${role} must be blocked from ${m} ${p}`,
      );
    }
  }

  for (let i = 0; i < 500; i += 1) {
    const unknownRole = `fuzz_role_${rng.fuzzString(12)}`;
    const m = rng.pick(methods);
    const p = `/v1/${rng.fuzzString(30)}`;
    if (!ALLOWED_ROLES.has(unknownRole)) {
      assert.equal(isRoleAllowedForRoute(unknownRole, m, p), false);
    }
    // Any path outside `/v1/` must always fail closed for every role.
    const nonV1 = `/${rng.fuzzString(20).replace(/^v1\//, "v2/")}`;
    for (const r of allRoles) {
      if (!nonV1.startsWith("/v1/")) {
        assert.equal(isRoleAllowedForRoute(r, m, nonV1), false);
      }
    }
  }
});

test("fuzz BFF HTTP server resists malformed cookies, traversal paths, and fuzzed JSON bodies", async () => {
  const rng = makePrng(0x42424242);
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
    const loginRes = await fetch(`${base}/api/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ principal: "fuzz-op", tenant_key: "platform", role: "auditor" }),
    });
    const sessionCookie = loginRes.headers.get("set-cookie").split(";")[0];
    const sess = await loginRes.json();

    const traversalPaths = [
      "/..%2fpackage.json",
      "/..%2f..%2fMakefile",
      "/%2e%2e/%2e%2e/README.md",
      "/%E0%A4%A",
    ];
    for (const p of traversalPaths) {
      const r = await fetch(`${base}${p}`);
      assert.ok([200, 400, 403, 404].includes(r.status));
      const text = await r.text();
      assert.ok(!text.includes('"corebank-backoffice"'), `leaked package.json via ${p}`);
    }

    // Randomized HTTP fuzzing across auth & proxy routes with corrupted cookies and payloads
    const targets = [
      "/api/auth/session",
      "/api/auth/login",
      "/api/auth/logout",
      "/api/auth/tenant",
      "/api/auth/step-up",
      "/api/customers/fuzz",
      "/api/v1/accounts",
      "/api/v1/transfers",
    ];
    for (let i = 0; i < 60; i += 1) {
      const target = rng.pick(targets);
      const method = rng.pick(["GET", "POST", "PUT", "DELETE"]);
      const poisonedCookie = `junk=%E0%A4%A; ${sessionCookie}; extra=${encodeURIComponent(rng.fuzzString(8))}`;
      const body =
        method === "GET"
          ? undefined
          : rng.pick([
              "{malformed",
              "[]",
              "null",
              "123",
              JSON.stringify({ principal: rng.fuzzString(12), code: rng.fuzzString(6) }),
            ]);

      const res = await fetch(`${base}${target}`, {
        method,
        headers: {
          cookie: poisonedCookie,
          "x-csrf-token": rng.int(2) === 0 ? sess.csrf_token : "wrong-csrf",
          "content-type": "application/json",
        },
        body,
      });
      // Must NEVER crash or emit 500/502 on fuzzed client input when upstream is healthy!
      assert.ok(
        res.status >= 200 && res.status < 500,
        `unexpected 5xx (${res.status}) on ${method} ${target} with body=${body}`,
      );
      assert.equal(res.headers.get("x-frame-options"), "DENY");
      assert.equal(res.headers.get("x-content-type-options"), "nosniff");
    }
  } finally {
    server.close();
  }
});
