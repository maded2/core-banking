# Core Banking Back Office (BFF + Web SPA)

Zero-dependency Node.js (>=22) Backend-for-Frontend (BFF) and single-page operational console for `corebank-backend`.

## Modules
- **Account Management:** Filterable, cursor-paginated directory (status/identifier filters + Load More) with clickable Account ID/Identifier links, dedicated Account Detail page (Customer PII via `GET /api/customers/:partyId`, Recent Movements/Deposits with clickable Transaction IDs, Holds & Freezes with step-up Release Hold, Account Audit Trail), freeze/unfreeze (step-up), and ledger integrity verification.
- **Payment Operations:** Filterable, cursor-paginated Payments queue (status / Overdue Only / Held Only filters + Load More, Overdue badge on past-due pending items, separate Amount/Currency columns, clickable Account/Payment links), dedicated Payment Detail page (`GET /api/v1/payments/:id`), reconciliation breaks (`reservation_not_captured`, `reservation_not_released`, `overdue_pending`), exact decimal Funding Positions, payment recall (`x-step-up`), batches, and schedules.
- **AML & Fraud Controls:** Screening decisions queue (`ours` / `scheme` overridable vs. `funding_partner` non-overridable hard stop), fraud holds queue with step-up Release Hold & dedicated Hold Detail page, Active Freezes Register table (with step-up Unfreeze), and fraud threshold settings.
- **Audit & Governance:** Filterable, cursor-paginated tenant-wide audit trail explorer (action/actor filters + Load More) with clickable entity/account/payment links, dedicated Audit Event Detail page, signed CSV/JSON export (`X-Content-SHA256`, raw byte download), Dead-Letter Command Queue (`TR-24`, `GET /v1/ops/dead-letters` with step-up Acknowledge/Resolve), maker-checker change authority queue (with step-up approve), disputes & reimbursement claims queues.
- **Account & Settings:** Top-bar signed-in operator pill, **Settings** page (principal, role, active tenant switch, step-up MFA, role permissions table), and top-bar **Log Out** button.
- **Navigation & Display:** Dedicated detail pages with top **← Back** button, breadcrumb path bar, 3-segment URL-hash deep-linking (`#<tab>/<type>/<id>`), browser Back/Forward (`history.pushState` / `popstate`), UTC human-readable dates/times (raw ISO on hover), and exact decimal string formatting (never IEEE-754 floats) with separate right-aligned **Amount** + **Currency** columns.
- **Migration Cut-Over:** `migration_admin` tab for batch dry-run parity gate and step-up commit.
- **Live Events Hook:** Authenticated `GET /api/events` SSE stream ready to bridge Pulsar `ledger-events`.

Related documentation: [back-office-spec.md](../docs/back-office-spec.md) · [back-office-openapi.yaml](../docs/back-office-openapi.yaml) · [back-office-tasks.md](../docs/back-office-tasks.md) · [replay-test-report.md](../docs/replay-test-report.md)

## Security Model
- Browser never receives `AUTH_HMAC_SECRET`; startup fails closed when `ALLOW_DEV_LOGIN=false` and `AUTH_HMAC_SECRET < 32` bytes.
- BFF issues `HttpOnly; SameSite=Strict` session cookies (`Secure` when `COOKIE_SECURE=true`, 15m idle / 8h absolute TTL) and enforces `X-CSRF-Token` on all mutations (including logout).
- **Fail-Closed RBAC Enforcement:** 9 Back Office roles enforced by explicit allowlist in `src/rbac.mjs` (unlisted routes return `403` before proxying), exposed via `/api/auth/session` (`permissions`), and enforced visually in `public/app.js` (tabs & action buttons).
- **Fail-Closed Dev-Only Stubs:** `/api/auth/login`, `/api/auth/step-up`, and `/api/customers/*` fail closed with `501` when `ALLOW_DEV_LOGIN=false`; tenant switching enforces `ALLOWED_TENANTS` and clears all client view/filter state.
- **Step-up MFA:** (`/api/auth/step-up`) grants a 5-minute server-side elevation before attaching `x-step-up: verified`.
- Outbound calls to `corebank-backend` are signed with the exact length-prefixed HMAC-SHA256 scheme in `backend/src/api/auth.rs`.

## Running Locally

```bash
export COREBANK_API_URL=http://127.0.0.1:3000
export AUTH_HMAC_SECRET="dev-secret-at-least-32-bytes-long-0000"
export LISTEN_PORT=4000
export ALLOW_DEV_LOGIN=true

cd backoffice
npm start
```

> In production, set `ALLOW_DEV_LOGIN=false`, terminate TLS (`COOKIE_SECURE=true`), and wire `/api/auth/login` + `/api/auth/step-up` to your enterprise OIDC/SAML + MFA provider.

## Tests & Code Coverage

```bash
cd backoffice
npm test
node --test --experimental-test-coverage test/*.test.mjs
```

Measured baseline (`4` tests passing via Node's built-in test runner):

| File | Line Coverage | Branch Coverage | Function Coverage |
|---|---:|---:|---:|
| `src/rbac.mjs` | `100.00%` | `100.00%` | `100.00%` |
| `src/hmac.mjs` | `97.92%` | `81.82%` | `100.00%` |
| `src/server.mjs` | `64.93%` | `60.34%` | `62.50%` |
| **Total (`backoffice/src/`)** | **`78.82%`** | **`63.91%`** | **`73.91%`** |
