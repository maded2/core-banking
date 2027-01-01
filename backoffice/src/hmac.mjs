import crypto from "node:crypto";

/**
 * Append a length-prefixed UTF-8 field using big-endian u64 length,
 * matching `backend/src/api/auth.rs::append_length_prefixed`.
 */
function appendLengthPrefixed(chunks, value) {
  const buf = Buffer.from(String(value), "utf8");
  const len = Buffer.alloc(8);
  len.writeBigUInt64BE(BigInt(buf.length));
  chunks.push(len, buf);
}

export function sha256Hex(bodyBytes) {
  return crypto.createHash("sha256").update(bodyBytes).digest("hex");
}

/**
 * Build the canonical length-prefixed payload expected by `corebank-backend`.
 */
export function canonicalAuthPayload({
  principal,
  tenantKey,
  role,
  stepUp,
  timestamp,
  nonce,
  method,
  pathAndQuery,
  idempotencyKey = "",
  body = Buffer.alloc(0),
}) {
  const bodyBuf = Buffer.isBuffer(body) ? body : Buffer.from(body, "utf8");
  const chunks = [];
  appendLengthPrefixed(chunks, principal);
  appendLengthPrefixed(chunks, tenantKey);
  appendLengthPrefixed(chunks, role);
  appendLengthPrefixed(chunks, stepUp ? "true" : "false");
  appendLengthPrefixed(chunks, String(timestamp));
  appendLengthPrefixed(chunks, nonce);
  appendLengthPrefixed(chunks, method.toUpperCase());
  appendLengthPrefixed(chunks, pathAndQuery);
  appendLengthPrefixed(chunks, idempotencyKey);
  appendLengthPrefixed(chunks, sha256Hex(bodyBuf));
  return Buffer.concat(chunks);
}

export function computeAuthSignature(secret, params) {
  const payload = canonicalAuthPayload(params);
  return crypto.createHmac("sha256", secret).update(payload).digest("hex");
}

export function buildSignedHeaders({
  secret,
  keyId = "",
  principal,
  tenantKey,
  role,
  stepUp = false,
  method,
  pathAndQuery,
  idempotencyKey = "",
  requestId = crypto.randomUUID(),
  body = Buffer.alloc(0),
  timestamp = Math.floor(Date.now() / 1000),
  nonce = crypto.randomUUID(),
}) {
  const headers = {
    "x-principal": principal,
    "x-tenant-key": tenantKey,
    "x-role": role,
    "x-request-id": requestId,
  };
  if (stepUp) {
    headers["x-step-up"] = "verified";
  }
  if (idempotencyKey) {
    headers["idempotency-key"] = idempotencyKey;
  }
  if (secret) {
    const trimmedKeyId = String(keyId ?? "").trim();
    if (trimmedKeyId) {
      headers["x-auth-key-id"] = trimmedKeyId;
    }
    headers["x-auth-timestamp"] = String(timestamp);
    headers["x-auth-nonce"] = nonce;
    headers["x-auth-signature"] = computeAuthSignature(secret, {
      principal,
      tenantKey,
      role,
      stepUp,
      timestamp,
      nonce,
      method,
      pathAndQuery,
      idempotencyKey,
      body,
    });
  }
  return headers;
}
