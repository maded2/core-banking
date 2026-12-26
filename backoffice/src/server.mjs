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

function loadCustomerDirectory(csvPath = DEFAULT_CUSTOMERS_CSV) {
  const map = new Map();
  if (!fs.existsSync(csvPath)) return map;
  const lines = fs.readFileSync(csvPath, "utf8").split(/\r?\n/).filter(Boolean);
  if (lines.length < 2) return map;
  const headers = lines[0].split(",").map((h) => h.trim());
  for (let i = 1; i < lines.length; i += 1) {
    const cols = lines[i].split(",");
    const rec = {};
    for (let j = 0; j < headers.length; j += 1) {
      rec[headers[j]] = (cols[j] ?? "").trim();
    }
    if (rec.customer_id) map.set(rec.customer_id, rec);
  }
  return map;
}

const SESSION_COOKIE = "cb_bo_session";
const IDLE_TTL_MS = 15 * 60 * 1000;
const ABSOLUTE_TTL_MS = 8 * 60 * 60 * 1000;
const STEP_UP_TTL_MS = 5 * 60 * 1000;
const MAX_BODY_BYTES = 1024 * 1024;

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
};

function setSecurityHeaders(res) {
  res.setHeader(
    "Content-Security-Policy",
    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
  );
  res.setHeader("X-Frame-Options", "DENY");
  res.setHeader("X-Content-Type-Options", "nosniff");
  res.setHeader("Referrer-Policy", "no-referrer");
  res.setHeader("Cache-Control", "no-store");
  res.setHeader("Pragma", "no-cache");
}

function sendJson(res, status, payload, extraHeaders = {}) {
  setSecurityHeaders(res);
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    ...extraHeaders,
  });
  res.end(JSON.stringify(payload));
}

function sendProblem(res, status, title, detail, requestId) {
  setSecurityHeaders(res);
  res.writeHead(status, {
    "Content-Type": "application/problem+json; charset=utf-8",
    ...(requestId ? { "x-request-id": requestId } : {}),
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

function parseCookies(cookieHeader = "") {
  const out = {};
  for (const part of cookieHeader.split(";")) {
    const idx = part.indexOf("=");
    if (idx === -1) continue;
    const k = part.slice(0, idx).trim();
    const v = part.slice(idx + 1).trim();
    out[k] = decodeURIComponent(v);
  }
  return out;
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
  const allowDevLogin =
    config.allowDevLogin ?? (process.env.ALLOW_DEV_LOGIN === "true");
  const cookieSecure = config.cookieSecure ?? (process.env.COOKIE_SECURE === "true");
  const fetchImpl = config.fetchImpl ?? fetch;

  const sessions = new Map();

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

    const url = new URL(req.url ?? "/", `http://${req.headers.host ?? "localhost"}`);
    const pathname = url.pathname;
    const method = (req.method ?? "GET").toUpperCase();

    try {
      // Health check
      if (method === "GET" && pathname === "/healthz") {
        return sendJson(res, 200, { status: "ok" });
      }

      // Optional SSE stream for live command/alert updates (BE-307 bridge hook)
      if (method === "GET" && pathname === "/api/events") {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId);
        setSecurityHeaders(res);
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
          res.write(`event: heartbeat\ndata: ${JSON.stringify({ ts: new Date().toISOString() })}\n\n`);
        }, 15000);
        req.on("close", () => clearInterval(timer));
        return;
      }

      // Session info
      if (method === "GET" && pathname === "/api/auth/session") {
        const active = getActiveSession(req);
        if (!active) return sendJson(res, 200, { authenticated: false });
        return sendJson(res, 200, {
          authenticated: true,
          ...publicSession(active.session),
        });
      }

      // Login (dev-mode stub; replace with OIDC callback in production)
      if (method === "POST" && pathname === "/api/auth/login") {
        if (!allowDevLogin) {
          return sendProblem(
            res,
            501,
            "OIDC login required",
            "ALLOW_DEV_LOGIN is disabled; configure enterprise OIDC/SAML SSO.",
            requestId,
          );
        }
        const raw = await readBody(req);
        const body = raw.length ? JSON.parse(raw.toString("utf8")) : {};
        const principal = String(body.principal ?? "").trim();
        const tenantKey = String(body.tenant_key ?? "platform").trim();
        const role = String(body.role ?? "ops_approver").trim().toLowerCase();
        if (!principal || !tenantKey || !ALLOWED_ROLES.has(role)) {
          return sendProblem(
            res,
            400,
            "Invalid login payload",
            "Provide non-empty principal, tenant_key, and a valid back office role.",
            requestId,
          );
        }
        const sid = crypto.randomBytes(32).toString("hex");
        const now = Date.now();
        const session = {
          principal,
          tenantKey,
          role,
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
        );
      }

      // Logout
      if (method === "POST" && pathname === "/api/auth/logout") {
        const active = getActiveSession(req);
        if (active) sessions.delete(active.sid);
        return sendJson(
          res,
          200,
          { authenticated: false },
          { "Set-Cookie": makeCookie("", 0) },
        );
      }

      // Tenant switch
      if (method === "POST" && pathname === "/api/auth/tenant") {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId);
        if (req.headers["x-csrf-token"] !== active.session.csrfToken) {
          return sendProblem(res, 403, "Forbidden", "Invalid CSRF token.", requestId);
        }
        const body = JSON.parse((await readBody(req)).toString("utf8") || "{}");
        const tenantKey = String(body.tenant_key ?? "").trim();
        if (!tenantKey) {
          return sendProblem(res, 400, "Bad request", "tenant_key is required.", requestId);
        }
        active.session.tenantKey = tenantKey;
        active.session.stepUpUntil = 0;
        return sendJson(res, 200, { authenticated: true, ...publicSession(active.session) });
      }

      // Step-up MFA grant (5 minutes)
      if (method === "POST" && pathname === "/api/auth/step-up") {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId);
        if (req.headers["x-csrf-token"] !== active.session.csrfToken) {
          return sendProblem(res, 403, "Forbidden", "Invalid CSRF token.", requestId);
        }
        const body = JSON.parse((await readBody(req)).toString("utf8") || "{}");
        if (allowDevLogin || (typeof body.code === "string" && /^\d{6}$/.test(body.code.trim()))) {
          active.session.stepUpUntil = Date.now() + STEP_UP_TTL_MS;
          return sendJson(res, 200, { authenticated: true, ...publicSession(active.session) });
        }
        return sendProblem(res, 400, "Bad request", "Valid 6-digit MFA code required.", requestId);
      }

      // Customer PII directory lookup (authenticated, backed by local replay fixtures)
      if (method === "GET" && pathname.startsWith("/api/customers/")) {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId);
        const partyId = decodeURIComponent(pathname.slice("/api/customers/".length)).trim();
        const directory = loadCustomerDirectory(process.env.CUSTOMERS_CSV_PATH || DEFAULT_CUSTOMERS_CSV);
        const customer = directory.get(partyId);
        if (!customer) {
          return sendProblem(res, 404, "Not found", `No customer PII record for party ${partyId}.`, requestId);
        }
        return sendJson(res, 200, customer);
      }

      // Signed proxy to corebank-backend `/v1/**`
      if (pathname.startsWith("/api/v1/")) {
        const active = getActiveSession(req);
        if (!active) return sendProblem(res, 401, "Unauthorized", "Login required.", requestId);

        const isMutation = !["GET", "HEAD", "OPTIONS"].includes(method);
        if (isMutation && req.headers["x-csrf-token"] !== active.session.csrfToken) {
          return sendProblem(res, 403, "Forbidden", "Invalid CSRF token.", requestId);
        }

        const backendPath = pathname.replace(/^\/api/, "");
        if (!isRoleAllowedForRoute(active.session.role, method, backendPath)) {
          return sendProblem(
            res,
            403,
            "Forbidden",
            `Role '${active.session.role}' is not permitted for ${method} ${backendPath}.`,
            requestId,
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
        setSecurityHeaders(res);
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
        if (!candidate.startsWith(PUBLIC_DIR)) {
          return sendProblem(res, 403, "Forbidden", "Invalid path.", requestId);
        }
        const filePath =
          fs.existsSync(candidate) && fs.statSync(candidate).isFile()
            ? candidate
            : path.join(PUBLIC_DIR, "index.html");
        const ext = path.extname(filePath);
        setSecurityHeaders(res);
        res.writeHead(200, { "Content-Type": MIME_TYPES[ext] ?? "application/octet-stream" });
        return fs.createReadStream(filePath).pipe(res);
      }

      return sendProblem(res, 404, "Not found", "Route not found.", requestId);
    } catch (err) {
      if (err && err.message === "REQUEST_TOO_LARGE") {
        return sendProblem(res, 413, "Payload too large", "Body exceeds 1 MiB.", requestId);
      }
      return sendProblem(
        res,
        502,
        "Upstream error",
        err instanceof Error ? err.message : "Failed to process request.",
        requestId,
      );
    }
  });
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const port = Number(process.env.LISTEN_PORT ?? 4000);
  const server = createBffServer();
  server.listen(port, "127.0.0.1", () => {
    console.log(`corebank-backoffice listening on http://127.0.0.1:${port}`);
  });
}
