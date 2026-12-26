# Core Banking Back Office (BFF + Web SPA)

Zero-dependency Node.js (>=22) Backend-for-Frontend (BFF) and single-page operational console for `corebank-backend`.

## Modules
- **Account Management:** Directory with clickable Account ID/Identifier links, dedicated Account Detail page (Customer PII via `GET /api/customers/:partyId`, Recent Movements/Deposits with clickable Transaction IDs, Holds & Freezes, Account Audit Trail), freeze/unfreeze (step-up), and ledger integrity verification.
- **Payment Operations:** Payments queue (separate Amount/Currency columns, clickable Account/Payment links), dedicated Payment Detail page (`GET /api/v1/payments/:id`), reconciliation breaks (`reservation_not_captured`, `reservation_not_released`, `overdue_pending`), funding positions, payment recall (`x-step-up`), batches, and schedules.
- **AML & Fraud Controls:** Screening decisions queue (`ours` / `scheme` overridable vs. `funding_partner` non-overridable hard stop), fraud holds queue with dedicated Hold Detail page, freeze register, and fraud threshold settings.
- **Audit & Governance:** Tenant-wide audit trail explorer with clickable entity/account/payment links, dedicated Audit Event Detail page, signed CSV/JSON export (`X-Content-SHA256`), maker-checker change authority queue (with step-up approve), disputes & reimbursement claims queues.
- **Account & Settings:** Top-bar signed-in operator pill, **Settings** page (principal, role, active tenant switch, step-up MFA, role permissions table), and top-bar **Log Out** button.
- **Navigation & Display:** Dedicated detail pages with top **← Back** button, breadcrumb path bar, URL-hash deep-linking, browser Back/Forward (`history.pushState` / `popstate`), human-readable dates/times (raw ISO on hover), and separate right-aligned **Amount** + **Currency** columns.
- **Migration Cut-Over:** `migration_admin` tab for batch dry-run parity gate and step-up commit.
- **Live Events Hook:** Authenticated `GET /api/events` SSE stream ready to bridge Pulsar `ledger-events`.

Related documentation: [back-office-spec.md](../docs/back-office-spec.md) · [back-office-openapi.yaml](../docs/back-office-openapi.yaml) · [back-office-tasks.md](../docs/back-office-tasks.md) · [replay-test-report.md](../docs/replay-test-report.md)

## Security Model
- Browser never receives `AUTH_HMAC_SECRET`.
- BFF issues `HttpOnly; SameSite=Strict` session cookies (15m idle / 8h absolute TTL) and enforces `X-CSRF-Token` on all mutations.
- **RBAC Enforcement:** 9 Back Office roles enforced by `src/rbac.mjs` (returns `403` before proxying), exposed via `/api/auth/session` (`permissions`), and enforced visually in `public/app.js` (tabs & action buttons).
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

## Tests

```bash
cd backoffice
npm test
```
