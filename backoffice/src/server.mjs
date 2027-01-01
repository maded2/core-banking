import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildSignedHeaders } from "./hmac.mjs";
import { ALLOWED_ROLES, ROLE_PERMISSIONS, isRoleAllowedForRoute } from "./rbac.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PUBLIC_DIR = path.resolve(__dirname, "..", "public");
const DEFAULT_CUSTOMERS_CSV = path.resolve(
  __dirname,
  "..",
  "..",
  "backend",
  "replay",
  "fixtures",
  "customers.csv",
);

const CUSTOMER_PII_FIELDS = [
  "customer_id",
  "customer_ref",
  "locale",
  "first_name",
  "last_name",
  "email",
  "dob",
  "address",
  "city",
  "postcode",
  "segment",
];

export function parseCsvLine(line) {
  const out = [];
  let cur = "";
  let inQuotes = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (inQuotes) {
      if (ch === '"' && line[i + 1] === '"') {
        cur += '"';
        i += 1;
      } else if (ch === '"') {
        inQuotes = false;
      } else {
        cur += ch;
      }
    } else if (ch === '"') {
      inQuotes = true;
    } else if (ch === ",") {
      out.push(cur.trim());
      cur = "";
    } else {
      cur += ch;
    }
  }
  out.push(cur.trim());
  return out;
}

export function loadCustomerDirectory(csvPath = DEFAULT_CUSTOMERS_CSV) {
  const map = new Map();
  if (!fs.existsSync(csvPath)) return map;
  const lines = fs.readFileSync(csvPath, "utf8").split(/\r?\n/).filter(Boolean);
  if (lines.length < 2) return map;
  const headers = parseCsvLine(lines[0]);
  for (let i = 1; i < lines.length; i += 1) {
    const cols = parseCsvLine(lines[i]);
    const raw = {};
    for (let j = 0; j < headers.length; j += 1) {
      raw[headers[j]] = cols[j] ?? "";
    }
    if (raw.customer_id) {
      // SEC-04: expose only CustomerPii OpenAPI fields (omit salary/rent/payday).
      const sanitized = {};
      for (const field of CUSTOMER_PII_FIELDS) {
        if (field in raw) sanitized[field] = raw[field];
      }
      map.set(raw.customer_id, sanitized);
    }
  }
  return map;
}

const SESSION_COOKIE = "cb_bo_session";
const IDLE_TTL_MS = 15 * 60 * 1000;
const ABSOLUTE_TTL_MS = 8 * 60 * 60 * 1000;
const STEP_UP_TTL_MS = 5 * 60 * 1000;
const MAX_BODY_BYTES = 1024 * 1024;
const DEFAULT_MAX_SESSIONS = 10_000;
const MAX_RATE_BUCKETS = 4_096;
const HOST_HEADER_RE = /^[a-zA-Z0-9.\-[\]:]+$/;

export function verifyCsrfToken(provided, expected) {
  if (typeof provided !== "string" || typeof expected !== "string" || !expected) {
    return false;
  }
  const a = Buffer.from(provided, "utf8");
  const b = Buffer.from(expected, "utf8");
  if (a.length !== b.length) return false;
  return crypto.timingSafeEqual(a, b);
}

export class BoundedSessionStore {
  constructor(maxSessions = DEFAULT_MAX_SESSIONS) {
    this.maxSessions = Math.max(1, Number(maxSessions) || DEFAULT_MAX_SESSIONS);
    this.map = new Map();
  }

  get(sid) {
    return this.map.get(sid);
  }

  delete(sid) {
    return this.map.delete(sid);
  }

  get size() {
    return this.map.size;
  }

  pruneExpired(now = Date.now()) {
    for (const [k, s] of this.map.entries()) {
      if (now - s.createdAt > ABSOLUTE_TTL_MS || now - s.lastSeenAt > IDLE_TTL_MS) {
        this.map.delete(k);
      }
    }
  }

  set(sid, session) {
    if (!this.map.has(sid) && this.map.size >= this.maxSessions) {
      this.pruneExpired(Date.now());
      if (this.map.size >= this.maxSessions) {
        // Evict the oldest-idle session (LRU by lastSeenAt).
        let oldestKey = null;
        let oldestSeen = Infinity;
        for (const [k, s] of this.map.entries()) {
          if (s.lastSeenAt < oldestSeen) {
            oldestSeen = s.lastSeenAt;
            oldestKey = k;
          }
        }
        if (oldestKey !== null) {
          this.map.delete(oldestKey);
        }
      }
    }
    this.map.set(sid, session);
  }
}

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
};

function setSecurityHeaders(res, { hsts = false } = {}) {
  res.setHeader(
    "Content-Security-Policy",
    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
  );
  res.setHeader("X-Frame-Options", "DENY");
  res.setHeader("X-Content-Type-Options", "nosniff");
  res.setHeader("Referrer-Policy", "no-referrer");
  res.setHeader("Cache-Control", "no-store");
  res.setHeader("Pragma", "no-cache");
  if (hsts) {
    res.setHeader("Strict-Transport-Security", "max-age=63072000; includeSubDomains");
  }
}

function sendJson(res, status, payload, extraHeaders = {}, secOpts = {}) {
  setSecurityHeaders(res, secOpts);
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    ...extraHeaders,
  });
  res.end(JSON.stringify(payload));
}

function sendProblem(res, status, title, detail, requestId, extraHeaders = {}, secOpts = {}) {
  setSecurityHeaders(res, secOpts);
  res.writeHead(status, {
    "Content-Type": "application/problem+json; charset=utf-8",
    ...(requestId ? { "x-request-id": requestId } : {}),
    ...extraHeaders,
  });
  res.end(
    JSON.stringify({
      type: `https://corebank.local/problems/${status}`,
      title,
      status,
      detail,
      ...(requestId ? { request_id: requestId } : {}),
    }),
  );
}

export function parseCookies(cookieHeader = "") {
  const out = Object.create(null);
  for (const part of String(cookieHeader).split(";")) {
    const idx = part.indexOf("=");
    if (idx === -1) continue;
    const k = part.slice(0, idx).trim();
    if (!k) continue;
    const v = part.slice(idx + 1).trim();
    try {
      out[k] = decodeURIComponent(v);
    } catch {
      out[k] = v;
    }
  }
  return out;
}

function parseJsonObject(rawBuf) {
  const text = rawBuf.toString("utf8").trim();
  if (!text) return {};
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    const err = new Error("INVALID_JSON");
    throw err;
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("INVALID_JSON");
  }
  return parsed;
}

async function readBody(req) {
  const chunks = [];
  let total = 0;
  for await (const chunk of req) {
    total += chunk.length;
    if (total > MAX_BODY_BYTES) {
      throw new Error("REQUEST_TOO_LARGE");
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

export function createBffServer(config = {}) {
  const apiUrl = (config.apiUrl ?? process.env.COREBANK_API_URL ?? "http://127.0.0.1:3000").replace(/\/+$/, "");
  const authSecret = config.authSecret ?? process.env.AUTH_HMAC_SECRET ?? "";
  const authKeyId = config.authKeyId ?? process.env.AUTH_HMAC_KEY_ID ?? "";
  const allowDevLogin =
    config.allowDevLogin ?? (process.env.ALLOW_DEV_LOGIN === "true");
  const cookieSecure =
    config.cookieSecure ??
    (process.env.COOKIE_SECURE !== undefined
      ? process.env.COOKIE_SECURE === "true"
      : !allowDevLogin);
  const secOpts = { hsts: cookieSecure };
  const fetchImpl = config.fetchImpl ?? fetch;
  const authVerifier = typeof config.authVerifier === "function" ? config.authVerifier : null;
  const stepUpVerifier = typeof config.stepUpVerifier === "function" ? config.stepUpVerifier : null;
  const maxSessions = Number(config.maxSessions ?? process.env.MAX_SESSIONS ?? DEFAULT_MAX_SESSIONS);
  const rateLimitPerMin = Math.max(
    0,
    Number(config.rateLimitPerMin ?? process.env.BFF_RATE_LIMIT_PER_MIN ?? 0) || 0,
  );
  // SEC-06: explicit tenant allowlist for tenant switching (comma-separated env or config array).
  const allowedTenantsRaw =
    config.allowedTenants ??
    (process.env.ALLOWED_TENANTS
      ? process.env.ALLOWED_TENANTS.split(",").map((s) => s.trim()).filter(Boolean)
      : null);
  const allowedTenants = allowedTenantsRaw ? new Set(allowedTenantsRaw) : null;

  // SEC-07: fail closed at startup when production mode lacks a strong AUTH_HMAC_SECRET.
  if (!allowDevLogin && authSecret.length < 32) {
    throw new Error(
      "AUTH_HMAC_SECRET (>= 32 bytes) is required when ALLOW_DEV_LOGIN is disabled.",
    );
  }

  const sessions = config.sessionStore ?? new BoundedSessionStore(maxSessions);
  const rateWindows = new Map();

  function checkRateLimit(key) {
    if (rateLimitPerMin <= 0) return null;
    const nowSec = Math.floor(Date.now() / 1000);
    const windowStart = nowSec - (nowSec % 60);
    if (rateWindows.size >= MAX_RATE_BUCKETS) {
      for (const [k, w] of rateWindows.entries()) {
        if (w.windowStart < windowStart) rateWindows.delete(k);
      }
      if (rateWindows.size >= MAX_RATE_BUCKETS && !rateWindows.has(key)) {
        return Math.max(1, windowStart + 60 - nowSec);
      }
    }
    let entry = rateWindows.get(key);
    if (!entry || entry.windowStart !== windowStart) {
      entry = { windowStart, count: 0 };
      rateWindows.set(key, entry);
    }
    if (entry.count >= rateLimitPerMin) {
      return Math.max(1, windowStart + 60 - nowSec);
    }
    entry.count += 1;
    return null;
  }

  function getActiveSession(req) {
    const cookies = parseCookies(req.headers.cookie);
    const sid = cookies[SESSION_COOKIE];
    if (!sid) return null;
    const session = sessions.get(sid);
    if (!session) return null;
    const now = Date.now();
    if (now - session.createdAt > ABSOLUTE_TTL_MS || now - session.lastSeenAt > IDLE_TTL_MS) {
      sessions.delete(sid);
      return null;
    }
    session.lastSeenAt = now;
    return { sid, session };
  }

  function makeCookie(value, maxAgeSeconds) {
    const parts = [
      `${SESSION_COOKIE}=${encodeURIComponent(value)}`,
      "HttpOnly",
      "SameSite=Strict",
      "Path=/",
      `Max-Age=${maxAgeSeconds}`,
    ];
    if (cookieSecure) parts.push("Secure");
    return parts.join("; ");
  }

  function publicSession(session) {
    const perms = ROLE_PERMISSIONS[session.role] ?? { label: session.role, tabs: [], actions: {} };
    return {
      principal: session.principal,
      tenant_key: session.tenantKey,
      role: session.role,
      role_label: perms.label,
      permissions: perms,
      csrf_token: session.csrfToken,
      step_up_active: session.stepUpUntil > Date.now(),
      step_up_until: session.stepUpUntil > Date.now() ? new Date(session.stepUpUntil).toISOString() : null,
      env: process.env.BACKOFFICE_ENV ?? "LOCAL",
    };
  }

  return http.createServer(async (req, res) => {
    const requestId =
      typeof req.headers["x-request-id"] === "string" && req.headers["x-request-id"].trim()
        ? req.headers["x-request-id"].trim()
        : crypto.randomUUID();
    res.setHeader("x-request-id", requestId);

    const rawHost =
      typeof req.headers.host === "string" && req.headers.host.trim()
        ? req.headers.host.trim()
        : "localhost";
    if (!HOST_HEADER_RE.test(rawHost)) {
      return sendProblem(res, 400, "Bad request", "Invalid Host header.", requestId, {}, secOpts);
    }
    let url;
    try {
      url = new URL(req.url ?? "/", `http://${rawHost}`);
    } catch {
      return sendProblem(res, 400, "Bad request", "Malformed request URL.", requestId, {}, secOpts);
    }
    const pathname = url.pathname;
    const method = (req.method ?? "GET").toUpperCase();

    try {
      // Health check
      if (method === "GET" && pathname === "/healthz") {
        return sendJson(res, 200, { status: "ok" }, {}, secOpts);
      }

      if (rateLimitPerMin > 0) {
        const activeForLimit = getActiveSession(req);
        const rateKey = activeForLimit
          ? `sid:${activeForLimit.sid}`
          : `ip:${req.socket?.remoteAddress ?? "anon"}`;
        const retryAfter = checkRateLimit(rateKey);
        if (retryAfter !== null) {
          return sendProblem(
            res,
            429,
            "Too many requests",
            "Rate limit exceeded; retry after the indicated window.",
            requestId,
            { "Retry-After": String(retryAfter) },
            secOpts,
          );
        }
      }

      // Optional SSE stream for live command/alert updates (BE-307 bridge hook)
      if (method === "GET" && pathname === "/api/events") {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId, {}, secOpts);
        setSecurityHeaders(res, secOpts);
        res.writeHead(200, {
          "Content-Type": "text/event-stream; charset=utf-8",
          Connection: "keep-alive",
        });
        res.write(
          `event: connected\ndata: ${JSON.stringify({
            tenant_key: active.session.tenantKey,
            pulsar_configured: Boolean(process.env.PULSAR_OUTBOX_TOPIC),
            ts: new Date().toISOString(),
          })}\n\n`,
        );
        const timer = setInterval(() => {
          const cur = sessions.get(active.sid);
          const now = Date.now();
          if (!cur || now - cur.createdAt > ABSOLUTE_TTL_MS || now - cur.lastSeenAt > IDLE_TTL_MS) {
            clearInterval(timer);
            res.end();
            return;
          }
          res.write(`event: heartbeat\ndata: ${JSON.stringify({ ts: new Date().toISOString() })}\n\n`);
        }, 15000);
        req.on("close", () => clearInterval(timer));
        return;
      }

      // Session info
      if (method === "GET" && pathname === "/api/auth/session") {
        const active = getActiveSession(req);
        if (!active) return sendJson(res, 200, { authenticated: false }, {}, secOpts);
        return sendJson(
          res,
          200,
          {
            authenticated: true,
            ...publicSession(active.session),
          },
          {},
          secOpts,
        );
      }

      // Login (production IdP verifier hook or dev-mode stub)
      if (method === "POST" && pathname === "/api/auth/login") {
        if (!allowDevLogin && !authVerifier) {
          return sendProblem(
            res,
            501,
            "OIDC login required",
            "ALLOW_DEV_LOGIN is disabled; configure enterprise OIDC/SAML SSO.",
            requestId,
            {},
            secOpts,
          );
        }
        const raw = await readBody(req);
        const body = parseJsonObject(raw);
        let principal;
        let tenantKey;
        let role;
        let sessionTenants = null;
        if (authVerifier) {
          const verified = await authVerifier(body, req);
          if (!verified || typeof verified !== "object") {
            return sendProblem(res, 401, "Unauthorized", "Authentication failed.", requestId, {}, secOpts);
          }
          principal = String(verified.principal ?? "").trim();
          tenantKey = String(verified.tenantKey ?? verified.tenant_key ?? "").trim();
          role = String(verified.role ?? "").trim().toLowerCase();
          if (Array.isArray(verified.allowedTenants)) {
            sessionTenants = new Set(verified.allowedTenants.map((t) => String(t).trim()).filter(Boolean));
          }
        } else {
          principal = String(body.principal ?? "").trim();
          tenantKey = String(body.tenant_key ?? "platform").trim();
          role = String(body.role ?? "ops_approver").trim().toLowerCase();
        }
        if (!principal || !tenantKey || !ALLOWED_ROLES.has(role)) {
          return sendProblem(
            res,
            400,
            "Invalid login payload",
            "Provide non-empty principal, tenant_key, and a valid back office role.",
            requestId,
            {},
            secOpts,
          );
        }
        const sid = crypto.randomBytes(32).toString("hex");
        const now = Date.now();
        const session = {
          principal,
          tenantKey,
          role,
          sessionTenants,
          csrfToken: crypto.randomBytes(24).toString("hex"),
          createdAt: now,
          lastSeenAt: now,
          stepUpUntil: 0,
        };
        sessions.set(sid, session);
        return sendJson(
          res,
          200,
          { authenticated: true, ...publicSession(session) },
          { "Set-Cookie": makeCookie(sid, Math.floor(ABSOLUTE_TTL_MS / 1000)) },
          secOpts,
        );
      }

      // Logout (SEC-07: enforce constant-time CSRF when an active session is present)
      if (method === "POST" && pathname === "/api/auth/logout") {
        const active = getActiveSession(req);
        if (active) {
          if (!verifyCsrfToken(req.headers["x-csrf-token"], active.session.csrfToken)) {
            return sendProblem(res, 403, "Forbidden", "Invalid CSRF token.", requestId, {}, secOpts);
          }
          sessions.delete(active.sid);
        }
        return sendJson(
          res,
          200,
          { authenticated: false },
          { "Set-Cookie": makeCookie("", 0) },
          secOpts,
        );
      }

      // Tenant switch (SEC-06: require explicit tenant allowlist authorization)
      if (method === "POST" && pathname === "/api/auth/tenant") {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId, {}, secOpts);
        if (!verifyCsrfToken(req.headers["x-csrf-token"], active.session.csrfToken)) {
          return sendProblem(res, 403, "Forbidden", "Invalid CSRF token.", requestId, {}, secOpts);
        }
        const body = parseJsonObject(await readBody(req));
        const tenantKey = String(body.tenant_key ?? "").trim();
        if (!tenantKey) {
          return sendProblem(res, 400, "Bad request", "tenant_key is required.", requestId, {}, secOpts);
        }
        const effectiveTenants = active.session.sessionTenants ?? allowedTenants;
        if (effectiveTenants && !effectiveTenants.has(tenantKey)) {
          return sendProblem(
            res,
            403,
            "Forbidden",
            `Tenant '${tenantKey}' is not authorized for this operator session.`,
            requestId,
            {},
            secOpts,
          );
        }
        if (!effectiveTenants && !allowDevLogin && tenantKey !== active.session.tenantKey) {
          return sendProblem(
            res,
            403,
            "Forbidden",
            "Cross-tenant switching requires explicit ALLOWED_TENANTS / IdP tenant entitlements.",
            requestId,
            {},
            secOpts,
          );
        }
        active.session.tenantKey = tenantKey;
        active.session.stepUpUntil = 0;
        return sendJson(res, 200, { authenticated: true, ...publicSession(active.session) }, {}, secOpts);
      }

      // Step-up MFA grant (5 minutes) — SEC-05: fail closed when ALLOW_DEV_LOGIN=false and no verifier
      if (method === "POST" && pathname === "/api/auth/step-up") {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId, {}, secOpts);
        if (!verifyCsrfToken(req.headers["x-csrf-token"], active.session.csrfToken)) {
          return sendProblem(res, 403, "Forbidden", "Invalid CSRF token.", requestId, {}, secOpts);
        }
        if (!allowDevLogin && !stepUpVerifier) {
          return sendProblem(
            res,
            501,
            "Step-up MFA provider required",
            "ALLOW_DEV_LOGIN is disabled; configure OIDC/WebAuthn/TOTP step-up verification.",
            requestId,
            {},
            secOpts,
          );
        }
        const body = parseJsonObject(await readBody(req));
        if (stepUpVerifier) {
          const ok = await stepUpVerifier(active.session, body, req);
          if (!ok) {
            return sendProblem(res, 401, "Unauthorized", "Step-up MFA verification failed.", requestId, {}, secOpts);
          }
          active.session.stepUpUntil = Date.now() + STEP_UP_TTL_MS;
          return sendJson(res, 200, { authenticated: true, ...publicSession(active.session) }, {}, secOpts);
        }
        if (typeof body.code === "string" && body.code.trim().length > 0) {
          active.session.stepUpUntil = Date.now() + STEP_UP_TTL_MS;
          return sendJson(res, 200, { authenticated: true, ...publicSession(active.session) }, {}, secOpts);
        }
        return sendProblem(res, 400, "Bad request", "MFA verification code required.", requestId, {}, secOpts);
      }

      // Customer PII directory lookup (SEC-04: dev-fixture only; fail closed in prod)
      if (method === "GET" && pathname.startsWith("/api/customers/")) {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId, {}, secOpts);
        if (!allowDevLogin) {
          return sendProblem(
            res,
            501,
            "Customer directory API required",
            "Local replay CSV PII lookup is disabled when ALLOW_DEV_LOGIN=false.",
            requestId,
            {},
            secOpts,
          );
        }
        let partyId;
        try {
          partyId = decodeURIComponent(pathname.slice("/api/customers/".length)).trim();
        } catch {
          return sendProblem(res, 400, "Bad request", "Malformed customer identifier encoding.", requestId, {}, secOpts);
        }
        const directory = loadCustomerDirectory(process.env.CUSTOMERS_CSV_PATH || DEFAULT_CUSTOMERS_CSV);
        const customer = directory.get(partyId);
        if (!customer) {
          return sendProblem(res, 404, "Not found", `No customer PII record for party ${partyId}.`, requestId, {}, secOpts);
        }
        return sendJson(res, 200, customer, {}, secOpts);
      }

      // Signed proxy to corebank-backend `/v1/**`
      if (pathname.startsWith("/api/v1/")) {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId, {}, secOpts);

        const isMutation = !["GET", "HEAD", "OPTIONS"].includes(method);
        if (isMutation && !verifyCsrfToken(req.headers["x-csrf-token"], active.session.csrfToken)) {
          return sendProblem(res, 403, "Forbidden", "Invalid CSRF token.", requestId, {}, secOpts);
        }

        const backendPath = pathname.replace(/^\/api/, "");
        if (!isRoleAllowedForRoute(active.session.role, method, backendPath)) {
          return sendProblem(
            res,
            403,
            "Forbidden",
            `Role '${active.session.role}' is not permitted for ${method} ${backendPath}.`,
            requestId,
            {},
            secOpts,
          );
        }

        const body = isMutation ? await readBody(req) : Buffer.alloc(0);
        const backendPathAndQuery = backendPath + url.search;
        const stepUp = active.session.stepUpUntil > Date.now();
        const clientIdem =
          typeof req.headers["idempotency-key"] === "string"
            ? req.headers["idempotency-key"].trim()
            : "";

        const signedHeaders = buildSignedHeaders({
          secret: authSecret,
          keyId: authKeyId,
          principal: active.session.principal,
          tenantKey: active.session.tenantKey,
          role: active.session.role,
          stepUp,
          method,
          pathAndQuery: backendPathAndQuery,
          idempotencyKey: clientIdem,
          requestId,
          body,
        });

        if (isMutation && body.length > 0) {
          signedHeaders["content-type"] = req.headers["content-type"] ?? "application/json";
        }

        const upstream = await fetchImpl(`${apiUrl}${backendPathAndQuery}`, {
          method,
          headers: signedHeaders,
          body: isMutation && body.length > 0 ? body : undefined,
        });

        const respBuf = Buffer.from(await upstream.arrayBuffer());
        setSecurityHeaders(res, secOpts);
        const passHeaders = {
          "Content-Type": upstream.headers.get("content-type") ?? "application/json",
        };
        const shaHeader = upstream.headers.get("x-content-sha256");
        if (shaHeader) passHeaders["x-content-sha256"] = shaHeader;
        const reqIdHeader = upstream.headers.get("x-request-id");
        if (reqIdHeader) passHeaders["x-request-id"] = reqIdHeader;

        res.writeHead(upstream.status, passHeaders);
        return res.end(respBuf);
      }

      // Static SPA serving
      if (method === "GET") {
        const rel = pathname === "/" ? "index.html" : pathname.replace(/^\/+/, "");
        const candidate = path.resolve(PUBLIC_DIR, rel);
        if (candidate !== PUBLIC_DIR && !candidate.startsWith(PUBLIC_DIR + path.sep)) {
          return sendProblem(res, 403, "Forbidden", "Invalid path.", requestId, {}, secOpts);
        }
        const filePath =
          fs.existsSync(candidate) && fs.statSync(candidate).isFile()
            ? candidate
            : path.join(PUBLIC_DIR, "index.html");
        const ext = path.extname(filePath);
        setSecurityHeaders(res, secOpts);
        res.writeHead(200, { "Content-Type": MIME_TYPES[ext] ?? "application/octet-stream" });
        return fs.createReadStream(filePath).pipe(res);
      }

      return sendProblem(res, 404, "Not found", "Route not found.", requestId, {}, secOpts);
    } catch (err) {
      if (err && err.message === "REQUEST_TOO_LARGE") {
        return sendProblem(res, 413, "Payload too large", "Body exceeds 1 MiB.", requestId, {}, secOpts);
      }
      if (err && err.message === "INVALID_JSON") {
        return sendProblem(res, 400, "Bad request", "Request body must be a valid JSON object.", requestId, {}, secOpts);
      }
      return sendProblem(
        res,
        502,
        "Upstream error",
        err instanceof Error ? err.message : "Failed to process request.",
        requestId,
        {},
        secOpts,
      );
    }
  });
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const port = Number(process.env.LISTEN_PORT ?? 4000);
  const host = process.env.LISTEN_HOST || "127.0.0.1";
  const server = createBffServer();
  server.listen(port, host, () => {
    console.log(`corebank-backoffice listening on http://${host}:${port}`);
  });
}
