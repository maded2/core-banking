const TAB_LABELS = {
  accounts: "Accounts",
  payments: "Payments",
  aml: "AML & Fraud",
  audit: "Audit Trail",
  migration: "Migration",
};

const state = {
  session: null,
  tab: "accounts",
  view: null,
  history: [],
  selectedAccountId: null,
  selectedPaymentId: null,
  filters: {
    accounts: { status: "", identifier: "" },
    payments: { status: "", overdue_only: false, held_only: false },
    audit: { action: "", actor: "" },
  },
};

function fmtAge(seconds) {
  const s = Math.max(0, Math.floor(Number(seconds) || 0));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${s % 60}s`;
  const hrs = Math.floor(s / 3600);
  const mins = Math.floor((s % 3600) / 60);
  return `${hrs}h ${mins}m`;
}

function isPaymentOverdue(p) {
  if (!p || p.status !== "pending" || !p.expected_by) return false;
  const d = new Date(p.expected_by);
  return !Number.isNaN(d.getTime()) && d.getTime() < Date.now();
}

function shortId(id) {
  const s = String(id ?? "");
  return s.length > 14 ? `${s.slice(0, 8)}…${s.slice(-4)}` : s;
}

function renderNavBar(crumbs) {
  const crumbHtml = crumbs
    .map((c, idx) => {
      const isLast = idx === crumbs.length - 1;
      if (isLast) return `<strong>${esc(c.label)}</strong>`;
      return `<a href="#" class="link" data-crumb-idx="${idx}">${esc(c.label)}</a>`;
    })
    .join(` <span class="muted">/</span> `);
  return `
    <div class="page-nav-bar">
      <button type="button" class="btn small" id="btn-nav-back">&larr; Back</button>
      <nav class="breadcrumb" aria-label="Breadcrumb">${crumbHtml}</nav>
    </div>
  `;
}

function bindNavBar(crumbs) {
  $("#btn-nav-back")?.addEventListener("click", () => navigateBack());
  crumbs.forEach((c, idx) => {
    if (idx < crumbs.length - 1 && typeof c.onClick === "function") {
      document.querySelector(`[data-crumb-idx="${idx}"]`)?.addEventListener("click", (ev) => {
        ev.preventDefault();
        c.onClick();
      });
    }
  });
}

function routeHash(tab, view) {
  if (!view) return `#${encodeURIComponent(tab)}`;
  return `#${encodeURIComponent(tab)}/${encodeURIComponent(view.type)}/${encodeURIComponent(view.id ?? "")}`;
}

function parseRouteHash(hashStr = window.location.hash) {
  const raw = hashStr.replace(/^#\/?/, "").trim();
  if (!raw) return null;
  const parts = raw.split("/").map((p) => decodeURIComponent(p));
  const tab = TAB_LABELS[parts[0]] ? parts[0] : "accounts";
  if (parts.length >= 3 && (parts[1] === "account" || parts[1] === "payment" || parts[1] === "settings")) {
    return { tab, view: { type: parts[1], id: parts[2] } };
  }
  return { tab, view: null };
}

async function navigateTo(tab, view = null, { push = true } = {}) {
  state.tab = tab;
  state.view = view;
  const entry = { tab, view };
  const hash = routeHash(tab, view);
  if (push) {
    state.history.push({ tab, view });
    window.history.pushState(entry, "", hash);
  } else {
    window.history.replaceState(entry, "", hash);
  }
  window.scrollTo({ top: 0, behavior: "auto" });
  await renderCurrentTab();
}

async function navigateBack() {
  if (window.history.length > 1 && state.history.length > 0) {
    window.history.back();
    return;
  }
  await navigateTo(state.tab, null, { push: false });
}

window.addEventListener("popstate", async (ev) => {
  if (ev.state && ev.state.tab) {
    state.tab = ev.state.tab;
    state.view = ev.state.view ?? null;
  } else {
    const parsed = parseRouteHash(window.location.hash);
    if (parsed) {
      state.tab = parsed.tab;
      state.view = parsed.view;
    } else {
      state.view = null;
    }
  }
  if (state.history.length > 0) state.history.pop();
  window.scrollTo({ top: 0, behavior: "auto" });
  if (state.session) await renderCurrentTab();
});

const DATE_FMT = new Intl.DateTimeFormat("en-GB", {
  day: "2-digit",
  month: "short",
  year: "numeric",
  timeZone: "UTC",
});
const DATETIME_FMT = new Intl.DateTimeFormat("en-GB", {
  day: "2-digit",
  month: "short",
  year: "numeric",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hour12: false,
  timeZone: "UTC",
});

function fmtDate(value) {
  if (!value) return "-";
  const s = String(value);
  const d = /^\d{4}-\d{2}-\d{2}$/.test(s) ? new Date(`${s}T00:00:00Z`) : new Date(s);
  if (Number.isNaN(d.getTime())) return esc(s);
  return `<span title="${esc(s)}">${esc(DATE_FMT.format(d))}</span>`;
}

function fmtDateTime(value) {
  if (!value) return "-";
  const s = String(value);
  const d = new Date(s);
  if (Number.isNaN(d.getTime())) return esc(s);
  return `<span title="${esc(s)}">${esc(DATETIME_FMT.format(d))}</span>`;
}

// DOM-09: exact decimal string formatting (never IEEE-754 Number/parseFloat for money).
function fmtAmount(value, currency = "") {
  if (value == null || value === "") return "-";
  const raw = String(value).trim();
  const match = /^([+-]?)(\d+)(?:\.(\d+))?$/.exec(raw);
  if (!match) return esc(raw);
  const sign = match[1] === "-" ? "-" : "";
  const intPart = match[2].replace(/^0+(?=\d)/, "");
  const fracRaw = match[3] ?? "";
  const digits = String(currency).toUpperCase() === "JPY" ? 0 : 2;
  const groupedInt = intPart.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  if (digits === 0) {
    return esc(`${sign}${groupedInt}`);
  }
  const fracPart = fracRaw.length >= digits
    ? fracRaw.replace(/0+$/, "").padEnd(digits, "0")
    : fracRaw.padEnd(digits, "0");
  return esc(`${sign}${groupedInt}.${fracPart}`);
}

function accountLink(id, label = null) {
  if (!id) return "-";
  return `<a href="#accounts/account/${esc(id)}" class="mono link" data-nav-account="${esc(id)}">${esc(label ?? id)}</a>`;
}

function paymentLink(id, label = null) {
  if (!id) return "-";
  return `<a href="#payments/payment/${esc(id)}" class="mono link" data-nav-payment="${esc(id)}">${esc(label ?? id)}</a>`;
}

function entityLink(entityType, entityId) {
  if (!entityId) return "-";
  const text = `${entityType}:${entityId}`;
  if (entityType === "account") return accountLink(entityId, text);
  if (entityType === "payment") return paymentLink(entityId, text);
  return `<span class="mono">${esc(text)}</span>`;
}

document.addEventListener("click", async (ev) => {
  const acctEl = ev.target.closest("[data-nav-account]");
  if (acctEl) {
    ev.preventDefault();
    const id = acctEl.dataset.navAccount;
    if (!id) return;
    await navigateTo("accounts", { type: "account", id });
    return;
  }
  const payEl = ev.target.closest("[data-nav-payment]");
  if (payEl) {
    ev.preventDefault();
    const id = payEl.dataset.navPayment;
    if (!id) return;
    await navigateTo("payments", { type: "payment", id });
  }
});

const $ = (sel) => document.querySelector(sel);

function esc(value) {
  return String(value ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function showBanner(msg, kind = "error") {
  const el = $("#alert-banner");
  el.textContent = msg;
  el.className = `alert ${kind === "info" ? "info" : ""}`;
}

function clearBanner() {
  $("#alert-banner").className = "alert hidden";
}

async function apiFetch(path, options = {}) {
  const headers = { ...(options.headers ?? {}) };
  if (state.session?.csrf_token && options.method && options.method !== "GET") {
    headers["x-csrf-token"] = state.session.csrf_token;
  }
  if (options.body && !headers["content-type"]) {
    headers["content-type"] = "application/json";
  }
  if (options.idempotent) {
    headers["idempotency-key"] = crypto.randomUUID();
  }
  const res = await fetch(path, { ...options, headers });
  const contentType = res.headers.get("content-type") ?? "";
  if (!res.ok) {
    if (contentType.includes("json")) {
      const problem = await res.json();
      const reqId = res.headers.get("x-request-id") ?? problem.request_id ?? "";
      throw new Error(`${problem.title ?? res.status}: ${problem.detail ?? ""}${reqId ? ` (req ${reqId})` : ""}`);
    }
    throw new Error(`HTTP ${res.status}`);
  }
  if (options.raw) {
    return { text: await res.text(), sha256: res.headers.get("x-content-sha256") };
  }
  if (contentType.includes("json")) return res.json();
  return { text: await res.text(), sha256: res.headers.get("x-content-sha256") };
}

function can(action) {
  return Boolean(state.session?.permissions?.actions?.[action]);
}

function allowedTabs() {
  return state.session?.permissions?.tabs ?? ["accounts"];
}

function renderSessionChrome() {
  const s = state.session;
  $("#login-view").classList.toggle("hidden", Boolean(s));
  $("#app-view").classList.toggle("hidden", !s);
  if (!s) return;
  $("#session-info").textContent = `${s.principal} — ${s.role_label ?? s.role}`;
  const acctBtn = $("#topbar-account-btn");
  if (acctBtn) acctBtn.textContent = `${s.principal} (${s.role})`;
  $("#tenant-switch-input").value = s.tenant_key;
  $("#env-badge").textContent = s.env ?? "LOCAL";
  const stepBadge = $("#stepup-badge");
  stepBadge.textContent = s.step_up_active ? "Step-Up: Verified" : "Step-Up: Off";
  stepBadge.className = `badge ${s.step_up_active ? "ok" : "warn"}`;

  const tabs = allowedTabs();
  document.querySelectorAll(".nav-btn").forEach((b) => {
    b.classList.toggle("hidden", !tabs.includes(b.dataset.tab));
  });
  if (!tabs.includes(state.tab)) {
    state.tab = tabs[0] ?? "accounts";
  }
}

async function renderAccounts(container) {
  const f = state.filters.accounts;
  const qs = new URLSearchParams({ limit: "50" });
  if (f.status) qs.set("status", f.status);
  if (f.identifier) qs.set("identifier", f.identifier);

  const page = await apiFetch(`/api/v1/accounts?${qs.toString()}`);
  const items = [...page.items];
  let nextCursor = page.next_cursor ?? null;

  const renderRows = (list) =>
    list
      .map(
        (a) => `<tr>
        <td>${accountLink(a.account_id)}</td>
        <td>${accountLink(a.account_id, a.identifier)}</td>
        <td>${esc(a.product_code)}</td>
        <td><span class="badge ${a.status === "open" ? "ok" : a.status === "frozen" ? "danger" : "warn"}">${esc(a.status)}</span></td>
        <td>${esc(a.active_holds_count)}</td>
        <td>${fmtDate(a.opened_on)}</td>
        <td><button class="btn small" data-action="inspect-account" data-id="${esc(a.account_id)}">Inspect</button></td>
      </tr>`,
      )
      .join("") || '<tr><td colspan="7" class="muted">No accounts found for this tenant.</td></tr>';

  container.innerHTML = `
    <h2>Account Management</h2>
    <div class="card">
      <div class="form-row" style="margin-bottom:0.75rem">
        <label>Status
          <select id="acct-filter-status">
            <option value="" ${f.status === "" ? "selected" : ""}>All</option>
            <option value="open" ${f.status === "open" ? "selected" : ""}>open</option>
            <option value="frozen" ${f.status === "frozen" ? "selected" : ""}>frozen</option>
            <option value="dormant" ${f.status === "dormant" ? "selected" : ""}>dormant</option>
            <option value="closed" ${f.status === "closed" ? "selected" : ""}>closed</option>
          </select>
        </label>
        <label>Identifier <input id="acct-filter-id" type="text" value="${esc(f.identifier)}" placeholder="e.g. GB..." style="width:180px" /></label>
        <button id="acct-filter-apply" class="btn small primary">Filter</button>
        <button id="acct-filter-clear" class="btn small">Reset</button>
      </div>
      <h3>Accounts (<span id="acct-count">${items.length}</span>)</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Account ID</th><th>Identifier</th><th>Product</th><th>Status</th><th>Active Holds</th><th>Opened</th><th>Action</th></tr></thead>
          <tbody id="acct-tbody">${renderRows(items)}</tbody>
        </table>
      </div>
      <div style="margin-top:0.75rem" id="acct-more-wrap">${
        nextCursor ? `<button id="acct-load-more" class="btn small">Load More</button>` : ""
      }</div>
    </div>
  `;

  const bindRowButtons = () => {
    container.querySelectorAll("[data-action='inspect-account']").forEach((btn) => {
      btn.addEventListener("click", () => navigateTo("accounts", { type: "account", id: btn.dataset.id }));
    });
  };
  bindRowButtons();

  $("#acct-filter-apply")?.addEventListener("click", async () => {
    state.filters.accounts = {
      status: $("#acct-filter-status").value,
      identifier: $("#acct-filter-id").value.trim(),
    };
    await renderAccounts(container);
  });
  $("#acct-filter-clear")?.addEventListener("click", async () => {
    state.filters.accounts = { status: "", identifier: "" };
    await renderAccounts(container);
  });

  const bindLoadMore = () => {
    $("#acct-load-more")?.addEventListener("click", async () => {
      if (!nextCursor) return;
      const moreQs = new URLSearchParams(qs);
      moreQs.set("cursor", nextCursor);
      try {
        const more = await apiFetch(`/api/v1/accounts?${moreQs.toString()}`);
        items.push(...more.items);
        nextCursor = more.next_cursor ?? null;
        $("#acct-tbody").innerHTML = renderRows(items);
        $("#acct-count").textContent = String(items.length);
        $("#acct-more-wrap").innerHTML = nextCursor
          ? `<button id="acct-load-more" class="btn small">Load More</button>`
          : "";
        bindRowButtons();
        bindLoadMore();
      } catch (e) {
        showBanner(e.message);
      }
    });
  };
  bindLoadMore();
}

async function renderAccountDetailPage(container, id) {
  const baseCrumbs = [
    { label: "Accounts", onClick: () => navigateTo("accounts", null) },
    { label: shortId(id) },
  ];
  container.innerHTML = `${renderNavBar(baseCrumbs)}<div class="card muted">Loading account <span class="mono">${esc(id)}</span>…</div>`;
  bindNavBar(baseCrumbs);

  let detail, movements, holds, freezes;
  try {
    [detail, movements, holds, freezes] = await Promise.all([
      apiFetch(`/api/v1/accounts/${id}`),
      apiFetch(`/api/v1/accounts/${id}/movements?limit=25`),
      apiFetch(`/api/v1/accounts/${id}/holds`),
      apiFetch(`/api/v1/accounts/${id}/freezes`),
    ]);
  } catch (e) {
    container.innerHTML = `${renderNavBar(baseCrumbs)}<div class="card"><span class="badge danger">Error</span> Failed to load account detail: ${esc(e.message)}</div>`;
    bindNavBar(baseCrumbs);
    showBanner(e.message);
    return;
  }

  const legalOwnerId =
    detail.owners?.find((o) => o.role === "legal_owner")?.party_id ??
    detail.owners?.[0]?.party_id ??
    null;

  const [pii, acctAudit] = await Promise.all([
    legalOwnerId
      ? apiFetch(`/api/customers/${encodeURIComponent(legalOwnerId)}`).catch(() => null)
      : Promise.resolve(null),
    apiFetch(`/api/v1/audit-trail?account_id=${encodeURIComponent(id)}&limit=50`).catch(() => ({
      items: [],
      unavailable: true,
    })),
  ]);

  const defaultCcy = movements.items[0]?.currency ?? "GBP";
  const crumbs = [
    { label: "Accounts", onClick: () => navigateTo("accounts", null) },
    { label: detail.identifier ?? shortId(id) },
  ];

  container.innerHTML = `
    ${renderNavBar(crumbs)}
    <div class="card">
      <h3>Account Detail — <span class="mono">${esc(detail.identifier ?? detail.account_id)}</span></h3>
      <p>
        ID: <span class="mono small">${esc(detail.account_id)}</span>
        &middot; Status: <span class="badge ${detail.status === "open" ? "ok" : detail.status === "frozen" ? "danger" : "warn"}">${esc(detail.status)}</span>
        &middot; Product: <strong>${esc(detail.product_code)}</strong>
        &middot; Operating Instructions: <strong>${esc(detail.operating_instructions)}</strong>
      </p>
      <div class="form-row">
        ${
          detail.status === "frozen"
            ? can("account_unfreeze")
              ? `<button class="btn primary small" id="btn-unfreeze">Unfreeze Account (Step-Up)</button>`
              : `<span class="badge warn">Unfreeze requires Checker / AML / Fraud</span>`
            : can("account_freeze")
              ? `<button class="btn danger small" id="btn-freeze">Freeze Account</button>`
              : ""
        }
        ${
          can("integrity_verify")
            ? `<label>Verify Chain Currency <input id="verify-ccy" value="${esc(defaultCcy)}" maxlength="3" style="width:70px" /></label>
               <button class="btn small" id="btn-verify-chain">Verify Integrity</button>`
            : ""
        }
      </div>
      <div id="integrity-result" class="small muted"></div>
    </div>
    <div class="card">
      <h3>Customer PII ${pii ? `— ${esc(pii.first_name)} ${esc(pii.last_name)} (${esc(pii.customer_ref)})` : ""}</h3>
      ${
        pii
          ? `<div class="table-wrap">
               <table>
                 <tbody>
                   <tr><th>Full Name</th><td><strong>${esc(pii.first_name)} ${esc(pii.last_name)}</strong></td><th>Customer Ref</th><td class="mono">${esc(pii.customer_ref)}</td></tr>
                   <tr><th>Email</th><td>${esc(pii.email)}</td><th>Date of Birth</th><td>${fmtDate(pii.dob)}</td></tr>
                   <tr><th>Address</th><td>${esc(pii.address)}, ${esc(pii.city)} ${esc(pii.postcode)}</td><th>Locale / Segment</th><td>${esc(pii.locale)} / ${esc(pii.segment)}</td></tr>
                   <tr><th>Party ID</th><td class="mono small" colspan="3">${esc(pii.customer_id)}</td></tr>
                 </tbody>
               </table>
             </div>`
          : `<p class="muted small">No PII record found for legal owner <span class="mono">${esc(legalOwnerId ?? "-")}</span>.</p>`
      }
    </div>
    <div class="grid-2">
      <div class="card">
        <h3>Recent Movements / Deposits (${movements.items.length})</h3>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Seq</th><th>Transaction ID</th><th style="text-align:right">Amount</th><th>Currency</th><th>Dir</th><th>Channel</th><th>Status</th><th>Booking</th><th>Action</th></tr></thead>
            <tbody>${
              movements.items
                .map(
                  (m, idx) => `<tr>
                    <td>${esc(m.chain_seq ?? "-")}</td>
                    <td><a href="#movement/${esc(m.id)}" class="mono link small" data-action="inspect-movement" data-idx="${idx}">${esc(m.id)}</a></td>
                    <td class="mono" style="text-align:right">${fmtAmount(m.amount, m.currency)}</td>
                    <td class="mono">${esc(m.currency)}</td>
                    <td>${esc(m.direction)}</td>
                    <td class="small">${esc(m.channel ?? "-")}</td>
                    <td>${esc(m.status)}</td>
                    <td>${fmtDate(m.booking_date)}</td>
                    <td><button class="btn small" data-action="inspect-movement" data-idx="${idx}">Inspect</button></td>
                  </tr>`,
                )
                .join("") || '<tr><td colspan="9" class="muted">No movements.</td></tr>'
            }</tbody>
          </table>
        </div>
      </div>
      <div class="card">
        <h3>Holds (${holds.items.length}) &amp; Freezes (${freezes.items.length})</h3>
        <p class="small muted">Freezes recorded: ${freezes.items.length}</p>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Kind</th><th style="text-align:right">Amount</th><th>Currency</th><th>Status</th><th>Expires</th><th>Action</th></tr></thead>
            <tbody>${
              holds.items
                .map(
                  (h, idx) => `<tr>
                    <td>${esc(h.kind)}</td>
                    <td class="mono" style="text-align:right">${fmtAmount(h.amount, h.currency)}</td>
                    <td class="mono">${esc(h.currency)}</td>
                    <td><span class="badge ${h.status === "released" ? "ok" : "warn"}">${esc(h.status)}</span></td>
                    <td>${fmtDateTime(h.expires_at)}</td>
                    <td style="white-space:nowrap;">
                      <button class="btn small" data-action="inspect-account-hold" data-idx="${idx}">Inspect</button>
                      ${
                        h.status === "active" && can("hold_release")
                          ? `<button class="btn small primary" data-action="release-hold" data-account-id="${esc(h.account_id ?? id)}" data-hold-id="${esc(h.id)}">Release (Step-Up)</button>`
                          : ""
                      }
                    </td>
                  </tr>`,
                )
                .join("") || '<tr><td colspan="6" class="muted">No holds.</td></tr>'
            }</tbody>
          </table>
        </div>
      </div>
    </div>
    <div class="card">
      <h3>Account Audit Trail (${acctAudit.items.length})</h3>
      ${
        acctAudit.unavailable
          ? `<p class="muted small">Audit trail unavailable for your current role.</p>`
          : `<div class="table-wrap">
               <table>
                 <thead><tr><th>When (UTC)</th><th>Actor</th><th>Action</th><th>Entity</th><th>Reason</th><th>Action</th></tr></thead>
                 <tbody>${
                   acctAudit.items
                     .map(
                       (e, idx) => `<tr>
                         <td class="small">${fmtDateTime(e.occurred_at)}</td>
                         <td>${esc(e.actor)}</td>
                         <td><span class="badge">${esc(e.action)}</span></td>
                         <td>${entityLink(e.entity_type, e.entity_id)}</td>
                         <td>${esc(e.reason ?? "-")}</td>
                         <td><button class="btn small" data-action="inspect-account-audit" data-idx="${idx}">Inspect</button></td>
                       </tr>`,
                     )
                     .join("") || '<tr><td colspan="6" class="muted">No audit entries for this account.</td></tr>'
                 }</tbody>
               </table>
             </div>`
      }
    </div>
  `;

  bindNavBar(crumbs);

  container.querySelectorAll("[data-action='inspect-movement']").forEach((el) => {
    el.addEventListener("click", (ev) => {
      ev.preventDefault();
      const m = movements.items[Number(el.dataset.idx)];
      if (m) {
        navigateTo("accounts", {
          type: "movement",
          id: m.id,
          data: m,
          accountId: id,
          accountLabel: detail.identifier ?? shortId(id),
        });
      }
    });
  });

  container.querySelectorAll("[data-action='inspect-account-hold']").forEach((btn) => {
    btn.addEventListener("click", () => {
      const h = holds.items[Number(btn.dataset.idx)];
      if (h) {
        navigateTo("accounts", {
          type: "hold",
          id: h.id,
          data: h,
          parentTab: "accounts",
          parentLabel: detail.identifier ?? shortId(id),
          accountId: id,
        });
      }
    });
  });

  container.querySelectorAll("[data-action='release-hold']").forEach((btn) => {
    btn.addEventListener("click", async () => {
      if (!confirm("Release this active hold? (Requires Step-Up MFA)")) return;
      try {
        await apiFetch(
          `/api/v1/accounts/${encodeURIComponent(btn.dataset.accountId)}/holds/${encodeURIComponent(btn.dataset.holdId)}/release`,
          { method: "POST", idempotent: true, body: JSON.stringify({}) },
        );
        showBanner("Hold released.", "info");
        await renderCurrentTab();
      } catch (e) {
        showBanner(e.message);
      }
    });
  });

  container.querySelectorAll("[data-action='inspect-account-audit']").forEach((btn) => {
    btn.addEventListener("click", () => {
      const e = acctAudit.items[Number(btn.dataset.idx)];
      if (e) {
        navigateTo("accounts", {
          type: "audit",
          id: e.id,
          data: e,
          parentTab: "accounts",
          parentLabel: detail.identifier ?? shortId(id),
          accountId: id,
        });
      }
    });
  });

  $("#btn-freeze")?.addEventListener("click", async () => {
    const reason = prompt("Reason for freezing account:");
    if (!reason) return;
    try {
      await apiFetch(`/api/v1/accounts/${id}/freeze`, {
        method: "POST",
        idempotent: true,
        body: JSON.stringify({ reason, scope: "full", duration_hours: 24 }),
      });
      showBanner("Account frozen.", "info");
      await renderCurrentTab();
    } catch (e) {
      showBanner(e.message);
    }
  });

  $("#btn-unfreeze")?.addEventListener("click", async () => {
    const reason = prompt("Reason for unfreezing account:");
    if (!reason) return;
    try {
      await apiFetch(`/api/v1/accounts/${id}/unfreeze`, {
        method: "POST",
        body: JSON.stringify({ reason }),
      });
      showBanner("Account unfrozen.", "info");
      await renderCurrentTab();
    } catch (e) {
      showBanner(e.message);
    }
  });

  $("#btn-verify-chain")?.addEventListener("click", async () => {
    const currency = ($("#verify-ccy").value || "USD").toUpperCase();
    try {
      const r = await apiFetch(`/api/v1/accounts/${id}/integrity/verify`, {
        method: "POST",
        body: JSON.stringify({ currency }),
      });
      $("#integrity-result").textContent = r.verified
        ? `Verified: ${r.checked_movements} movements (tip_seq=${r.tip_seq}).`
        : `INTEGRITY FAILURE: ${r.failure_reason} (${r.violation_count} violations).`;
    } catch (e) {
      showBanner(e.message);
    }
  });
}

function renderMovementDetailPage(container, view) {
  const m = view.data;
  const crumbs = [
    { label: "Accounts", onClick: () => navigateTo("accounts", null) },
    {
      label: view.accountLabel ?? shortId(view.accountId),
      onClick: () => navigateTo("accounts", { type: "account", id: view.accountId }),
    },
    { label: `Movement ${shortId(m.id)}` },
  ];
  container.innerHTML = `
    ${renderNavBar(crumbs)}
    <div class="card">
      <h3>Movement / Deposit Detail — <span class="mono">${esc(m.id)}</span></h3>
      <div class="table-wrap">
        <table>
          <tbody>
            <tr><th>Account</th><td colspan="3">${accountLink(view.accountId, view.accountLabel ?? view.accountId)}</td></tr>
            <tr><th>Chain Seq</th><td class="mono">${esc(m.chain_seq ?? "-")}</td><th>Direction</th><td>${esc(m.direction)}</td></tr>
            <tr><th>Amount</th><td class="mono"><strong>${fmtAmount(m.amount, m.currency)}</strong></td><th>Currency</th><td class="mono"><strong>${esc(m.currency)}</strong></td></tr>
            <tr><th>Status</th><td><span class="badge ${m.status === "cleared" ? "ok" : m.status === "failed" ? "danger" : "warn"}">${esc(m.status)}</span></td><th>Channel</th><td>${esc(m.channel ?? "-")}</td></tr>
            <tr><th>Reference</th><td>${esc(m.reference ?? "-")}</td><th>Reason</th><td>${esc(m.reason ?? "-")}</td></tr>
            <tr><th>Value Date</th><td>${fmtDate(m.value_date)}</td><th>Booking Date</th><td>${fmtDate(m.booking_date)}</td></tr>
            <tr><th>Initiated By</th><td>${esc(m.initiated_by ?? "-")}</td><th>Approved By</th><td>${esc(m.approved_by ?? "-")}</td></tr>
            <tr><th>Recorded At</th><td class="small" colspan="3">${fmtDateTime(m.recorded_at)}</td></tr>
          </tbody>
        </table>
      </div>
    </div>
  `;
  bindNavBar(crumbs);
}

async function renderPaymentDetailPage(container, view) {
  const paymentId = view.id;
  const crumbs = [
    { label: "Payments", onClick: () => navigateTo("payments", null) },
    { label: `Payment ${shortId(paymentId)}` },
  ];
  container.innerHTML = `${renderNavBar(crumbs)}<div class="card muted">Loading payment <span class="mono">${esc(paymentId)}</span>…</div>`;
  bindNavBar(crumbs);

  let p = view.data ?? null;
  let statusDetail = {};
  try {
    statusDetail = await apiFetch(`/api/v1/payments/${paymentId}`);
    if (!p) {
      const list = await apiFetch("/api/v1/payments?limit=200").catch(() => ({ items: [] }));
      p = list.items.find((row) => row.id === paymentId) ?? { id: paymentId };
    }
  } catch (e) {
    container.innerHTML = `${renderNavBar(crumbs)}<div class="card"><span class="badge danger">Error</span> Failed to load payment: ${esc(e.message)}</div>`;
    bindNavBar(crumbs);
    showBanner(e.message);
    return;
  }

  container.innerHTML = `
    ${renderNavBar(crumbs)}
    <div class="card">
      <h3>Payment Detail — <span class="mono">${esc(p.id)}</span></h3>
      <div class="table-wrap">
        <table>
          <tbody>
            <tr><th>Account ID</th><td>${accountLink(p.account_id)}</td><th>Beneficiary ID</th><td class="mono">${esc(p.beneficiary_id ?? "-")}</td></tr>
            <tr><th>Amount</th><td class="mono"><strong>${fmtAmount(p.amount, p.currency)}</strong></td><th>Currency</th><td class="mono"><strong>${esc(p.currency ?? "-")}</strong></td></tr>
            <tr><th>Status / State</th><td><span class="badge ${(statusDetail.state ?? p.status) === "completed" ? "ok" : (statusDetail.state ?? p.status) === "failed" ? "danger" : "warn"}">${esc(statusDetail.state ?? p.status ?? "-")}</span></td><th>Instant Requested</th><td>${p.instant_requested == null ? "-" : p.instant_requested ? "Yes" : "No"}</td></tr>
            <tr><th>Active Hold</th><td>${p.has_active_hold == null ? "-" : p.has_active_hold ? "Yes" : "No"}</td><th>Submitted At</th><td class="small">${fmtDateTime(p.submitted_at)}</td></tr>
            <tr><th>Expected By</th><td class="small">${fmtDateTime(statusDetail.expected_by ?? p.expected_by)}</td><th>Completed At</th><td class="small">${fmtDateTime(statusDetail.completed_at ?? p.completed_at)}</td></tr>
            <tr><th>Failed At</th><td class="small">${fmtDateTime(statusDetail.failed_at ?? p.failed_at)}</td><th>Failure Reason</th><td>${esc(statusDetail.failure_reason ?? "-")}</td></tr>
          </tbody>
        </table>
      </div>
    </div>
  `;
  bindNavBar(crumbs);
}

function renderHoldDetailPage(container, view) {
  const h = view.data;
  const crumbs =
    view.accountId
      ? [
          { label: "Accounts", onClick: () => navigateTo("accounts", null) },
          {
            label: view.parentLabel ?? shortId(view.accountId),
            onClick: () => navigateTo("accounts", { type: "account", id: view.accountId }),
          },
          { label: `Hold ${shortId(h.id)}` },
        ]
      : [
          { label: "AML & Fraud", onClick: () => navigateTo("aml", null) },
          { label: `Hold ${shortId(h.id)}` },
        ];
  container.innerHTML = `
    ${renderNavBar(crumbs)}
    <div class="card">
      <h3>Hold Detail — <span class="mono">${esc(h.id ?? "-")}</span></h3>
      <div class="table-wrap">
        <table>
          <tbody>
            <tr><th>Account ID</th><td>${accountLink(h.account_id)}</td><th>Kind</th><td>${esc(h.kind ?? "-")}</td></tr>
            <tr><th>Amount</th><td class="mono"><strong>${fmtAmount(h.amount, h.currency)}</strong></td><th>Currency</th><td class="mono"><strong>${esc(h.currency)}</strong></td></tr>
            <tr><th>Status</th><td><span class="badge ${h.status === "released" ? "ok" : "warn"}">${esc(h.status)}</span></td><th>Expires At</th><td class="small">${fmtDateTime(h.expires_at)}</td></tr>
            <tr><th>Movement ID</th><td class="mono small">${esc(h.movement_id ?? "-")}</td><th>Payment ID</th><td>${h.payment_id ? paymentLink(h.payment_id) : "-"}</td></tr>
            <tr><th>Reason</th><td>${esc(h.reason ?? "-")}</td><th>Authorising Party</th><td>${esc(h.authorising_party ?? "-")}</td></tr>
            <tr><th>Released By</th><td colspan="3">${esc(h.released_by ?? "-")}</td></tr>
          </tbody>
        </table>
      </div>
      ${
        h.status === "active" && can("hold_release") && (h.account_id || view.accountId)
          ? `<div class="form-row" style="margin-top:0.75rem">
               <button class="btn primary small" id="btn-release-hold-detail">Release Hold (Step-Up)</button>
             </div>`
          : ""
      }
    </div>
  `;
  bindNavBar(crumbs);
  $("#btn-release-hold-detail")?.addEventListener("click", async () => {
    const acctId = h.account_id ?? view.accountId;
    if (!acctId || !confirm("Release this active hold? (Requires Step-Up MFA)")) return;
    try {
      await apiFetch(
        `/api/v1/accounts/${encodeURIComponent(acctId)}/holds/${encodeURIComponent(h.id)}/release`,
        { method: "POST", idempotent: true, body: JSON.stringify({}) },
      );
      showBanner("Hold released.", "info");
      await navigateBack();
    } catch (e) {
      showBanner(e.message);
    }
  });
}

function renderAuditDetailPage(container, view) {
  const e = view.data;
  const crumbs =
    view.parentTab === "accounts" && view.accountId
      ? [
          { label: "Accounts", onClick: () => navigateTo("accounts", null) },
          {
            label: view.parentLabel ?? shortId(view.accountId),
            onClick: () => navigateTo("accounts", { type: "account", id: view.accountId }),
          },
          { label: `Audit Event #${e.id ?? "-"}` },
        ]
      : [
          { label: "Audit Trail", onClick: () => navigateTo("audit", null) },
          { label: `Event #${e.id ?? "-"}` },
        ];
  container.innerHTML = `
    ${renderNavBar(crumbs)}
    <div class="card">
      <h3>Audit Event Detail — <span class="mono">#${esc(e.id ?? "-")} (${esc(e.action)})</span></h3>
      <div class="table-wrap">
        <table>
          <tbody>
            <tr><th>Event ID</th><td class="mono">${esc(e.id ?? "-")}</td><th>Occurred At</th><td class="small">${fmtDateTime(e.occurred_at)}</td></tr>
            <tr><th>Actor</th><td><strong>${esc(e.actor)}</strong></td><th>Action</th><td><span class="badge">${esc(e.action)}</span></td></tr>
            <tr><th>Entity Type</th><td>${esc(e.entity_type)}</td><th>Entity ID</th><td>${entityLink(e.entity_type, e.entity_id)}</td></tr>
            <tr><th>Account ID</th><td>${accountLink(e.account_id)}</td><th>Reason</th><td>${esc(e.reason ?? "-")}</td></tr>
            <tr><th>Detail Payload</th><td colspan="3"><pre class="mono small" style="margin:0;white-space:pre-wrap;">${esc(JSON.stringify(e.detail ?? {}, null, 2))}</pre></td></tr>
          </tbody>
        </table>
      </div>
    </div>
  `;
  bindNavBar(crumbs);
}

async function renderPayments(container) {
  const pf = state.filters.payments;
  const payQs = new URLSearchParams({ limit: "50" });
  if (pf.status) payQs.set("status", pf.status);
  if (pf.overdue_only) payQs.set("overdue_only", "true");
  if (pf.held_only) payQs.set("held_only", "true");

  const [payments, breaks, funding] = await Promise.all([
    apiFetch(`/api/v1/payments?${payQs.toString()}`),
    apiFetch("/api/v1/reconciliation/breaks"),
    apiFetch("/api/v1/funding/positions"),
  ]);
  const payItems = [...payments.items];
  let payNextCursor = payments.next_cursor ?? null;

  const renderPaymentRows = (list) =>
    list
      .map(
        (p, idx) => `<tr>
                  <td>${paymentLink(p.id)}</td>
                  <td>${accountLink(p.account_id)}</td>
                  <td class="mono" style="text-align:right">${fmtAmount(p.amount, p.currency)}</td>
                  <td class="mono">${esc(p.currency)}</td>
                  <td>
                    <span class="badge ${p.status === "completed" ? "ok" : p.status === "failed" ? "danger" : "warn"}">${esc(p.status)}</span>
                    ${isPaymentOverdue(p) ? '<span class="badge danger">Overdue</span>' : ""}
                  </td>
                  <td>${p.has_active_hold ? '<span class="badge warn">Held</span>' : "-"}</td>
                  <td>${fmtDateTime(p.expected_by)}</td>
                  <td style="white-space:nowrap;">
                    <button class="btn small" data-action="inspect-payment" data-idx="${idx}" data-id="${esc(p.id)}">Inspect</button>
                    ${
                      can("payment_recall")
                        ? `<button class="btn small" data-action="recall" data-id="${esc(p.id)}">Recall</button>`
                        : ""
                    }
                  </td>
                </tr>`,
      )
      .join("") || '<tr><td colspan="8" class="muted">No payments found.</td></tr>';

  container.innerHTML = `
    <h2>Payment Operations &amp; Reconciliation</h2>
    <div class="card">
      <h3>Reconciliation Breaks (${breaks.items.length})</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Payment ID</th><th>Kind</th><th style="text-align:right">Amount</th><th>Currency</th><th>Context</th></tr></thead>
          <tbody>${
            breaks.items
              .map(
                (b) => `<tr>
                  <td>${paymentLink(b.payment_id)}</td>
                  <td><span class="badge danger">${esc(b.kind)}</span></td>
                  <td class="mono" style="text-align:right">${fmtAmount(b.amount, b.currency)}</td>
                  <td class="mono">${esc(b.currency)}</td>
                  <td>${esc(b.context)}</td>
                </tr>`,
              )
              .join("") || '<tr><td colspan="5" class="muted">No breaks detected.</td></tr>'
          }</tbody>
        </table>
      </div>
    </div>
    <div class="card">
      <div class="form-row" style="margin-bottom:0.75rem">
        <label>Status
          <select id="pay-filter-status">
            <option value="" ${pf.status === "" ? "selected" : ""}>All</option>
            <option value="pending" ${pf.status === "pending" ? "selected" : ""}>pending</option>
            <option value="completed" ${pf.status === "completed" ? "selected" : ""}>completed</option>
            <option value="failed" ${pf.status === "failed" ? "selected" : ""}>failed</option>
          </select>
        </label>
        <label><input id="pay-filter-overdue" type="checkbox" ${pf.overdue_only ? "checked" : ""} /> Overdue Only</label>
        <label><input id="pay-filter-held" type="checkbox" ${pf.held_only ? "checked" : ""} /> Held Only</label>
        <button id="pay-filter-apply" class="btn small primary">Filter</button>
        <button id="pay-filter-clear" class="btn small">Reset</button>
      </div>
      <h3>Payments Queue (<span id="pay-count">${payItems.length}</span>)</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Payment ID</th><th>Account</th><th style="text-align:right">Amount</th><th>Currency</th><th>Status</th><th>Held</th><th>Expected By</th><th>Action</th></tr></thead>
          <tbody id="pay-tbody">${renderPaymentRows(payItems)}</tbody>
        </table>
      </div>
      <div style="margin-top:0.75rem" id="pay-more-wrap">${
        payNextCursor ? `<button id="pay-load-more" class="btn small">Load More</button>` : ""
      }</div>
    </div>
    <div class="card">
      <h3>Funding Positions (${funding.items.length})</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Currency</th><th style="text-align:right">Available</th><th>Route Confirmed</th><th>Partner</th></tr></thead>
          <tbody>${
            funding.items
              .map(
                (f) => `<tr>
                  <td class="mono">${esc(f.currency)}</td>
                  <td class="mono" style="text-align:right">${fmtAmount(f.available, f.currency)}</td>
                  <td>${f.route_confirmed ? "Yes" : "No"}</td>
                  <td>${esc(f.partner ?? "-")}</td>
                </tr>`,
              )
              .join("") || '<tr><td colspan="4" class="muted">No funding positions configured.</td></tr>'
          }</tbody>
        </table>
      </div>
    </div>
  `;

  const bindPaymentActions = () => {
    container.querySelectorAll("[data-action='inspect-payment']").forEach((btn) => {
      btn.addEventListener("click", () => {
        const p = payItems[Number(btn.dataset.idx)];
        if (p) navigateTo("payments", { type: "payment", id: p.id, data: p });
      });
    });

    container.querySelectorAll("[data-action='recall']").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const reason = prompt("Reason for payment recall:");
        if (!reason) return;
        try {
          await apiFetch(`/api/v1/payments/${btn.dataset.id}/recall`, {
            method: "POST",
            body: JSON.stringify({ reason }),
          });
          showBanner("Recall requested.", "info");
        } catch (e) {
          showBanner(e.message);
        }
      });
    });
  };
  bindPaymentActions();

  $("#pay-filter-apply")?.addEventListener("click", async () => {
    state.filters.payments = {
      status: $("#pay-filter-status").value,
      overdue_only: $("#pay-filter-overdue").checked,
      held_only: $("#pay-filter-held").checked,
    };
    await renderPayments(container);
  });
  $("#pay-filter-clear")?.addEventListener("click", async () => {
    state.filters.payments = { status: "", overdue_only: false, held_only: false };
    await renderPayments(container);
  });

  const bindPayLoadMore = () => {
    $("#pay-load-more")?.addEventListener("click", async () => {
      if (!payNextCursor) return;
      const moreQs = new URLSearchParams(payQs);
      moreQs.set("cursor", payNextCursor);
      try {
        const more = await apiFetch(`/api/v1/payments?${moreQs.toString()}`);
        payItems.push(...more.items);
        payNextCursor = more.next_cursor ?? null;
        $("#pay-tbody").innerHTML = renderPaymentRows(payItems);
        $("#pay-count").textContent = String(payItems.length);
        $("#pay-more-wrap").innerHTML = payNextCursor
          ? `<button id="pay-load-more" class="btn small">Load More</button>`
          : "";
        bindPaymentActions();
        bindPayLoadMore();
      } catch (e) {
        showBanner(e.message);
      }
    });
  };
  bindPayLoadMore();

  // Extended Payment Ops: Batches (FE-301) & Schedules (FE-302)
  const extDiv = document.createElement("div");
  extDiv.className = "grid-2";
  extDiv.innerHTML = `
    ${
      can("batch_submit")
        ? `<div class="card">
             <h3>Bulk Payment Batch Upload (max 100 items)</h3>
             <div class="form-row">
               <label>Account ID <input id="batch-acct" type="text" placeholder="UUID" style="width:220px" /></label>
               <label>Currency <input id="batch-ccy" type="text" value="USD" maxlength="3" style="width:65px" /></label>
             </div>
             <label class="small">Items JSON array <textarea id="batch-items" rows="3" style="width:100%" placeholder='[{"beneficiary_id":"...","amount":"10.00","reference":"inv-1"}]'></textarea></label>
             <div style="margin-top:0.5rem"><button id="btn-submit-batch" class="btn primary small">Submit Batch</button></div>
           </div>`
        : ""
    }
    <div class="card">
      <h3>Recurring Schedules Lookup</h3>
      <div class="form-row">
        <label>Account ID <input id="sched-acct" type="text" placeholder="UUID" style="width:220px" /></label>
        <button id="btn-load-sched" class="btn small">Load Schedules</button>
      </div>
      <div id="sched-list" class="small muted">Enter an account ID to inspect/manage schedules.</div>
    </div>
  `;
  container.appendChild(extDiv);

  $("#btn-submit-batch")?.addEventListener("click", async () => {
    const accountId = $("#batch-acct").value.trim();
    const currency = ($("#batch-ccy").value || "USD").toUpperCase();
    let items;
    try {
      items = JSON.parse($("#batch-items").value);
    } catch {
      return showBanner("Invalid JSON array for batch items.");
    }
    if (!Array.isArray(items) || items.length === 0 || items.length > 100) {
      return showBanner("Batch must contain between 1 and 100 items.");
    }
    try {
      await apiFetch(`/api/v1/accounts/${accountId}/batches`, {
        method: "POST",
        idempotent: true,
        body: JSON.stringify({ currency, items }),
      });
      showBanner("Batch submitted.", "info");
    } catch (e) {
      showBanner(e.message);
    }
  });

  $("#btn-load-sched")?.addEventListener("click", async () => {
    const accountId = $("#sched-acct").value.trim();
    const host = $("#sched-list");
    try {
      const data = await apiFetch(`/api/v1/accounts/${accountId}/schedules`);
      if (!data.items.length) {
        host.textContent = "No schedules for this account.";
        return;
      }
      host.innerHTML = `<table><thead><tr><th style="text-align:right">Amount</th><th>Currency</th><th>Freq</th><th>Next Run</th><th>Status</th><th>Action</th></tr></thead><tbody>${data.items
        .map(
          (s) => `<tr>
            <td class="mono" style="text-align:right">${fmtAmount(s.amount, s.currency)}</td>
            <td class="mono">${esc(s.currency)}</td>
            <td>${esc(s.frequency)}</td>
            <td>${fmtDate(s.next_run_date)}</td>
            <td>${esc(s.status)}</td>
            <td>${
              can("schedule_manage")
                ? `<button class="btn small" data-sched-action="skip_next" data-id="${esc(s.id)}">Skip</button>
                   <button class="btn small danger" data-sched-action="cancel" data-id="${esc(s.id)}">Cancel</button>`
                : `<span class="muted small">Read-only</span>`
            }</td>
          </tr>`,
        )
        .join("")}</tbody></table>`;
      host.querySelectorAll("[data-sched-action]").forEach((b) => {
        b.addEventListener("click", async () => {
          try {
            await apiFetch(`/api/v1/schedules/${b.dataset.id}`, {
              method: "PATCH",
              body: JSON.stringify({ action: b.dataset.schedAction }),
            });
            showBanner(`Schedule updated (${b.dataset.schedAction}).`, "info");
            $("#btn-load-sched").click();
          } catch (e) {
            showBanner(e.message);
          }
        });
      });
    } catch (e) {
      showBanner(e.message);
    }
  });
}

async function renderAml(container) {
  const [decisions, holds, freezes, settings] = await Promise.all([
    apiFetch("/api/v1/aml/screening-decisions?limit=50"),
    apiFetch("/api/v1/fraud/holds?limit=50"),
    apiFetch("/api/v1/fraud/freezes?active_only=true&limit=50"),
    apiFetch("/api/v1/fraud/settings"),
  ]);

  container.innerHTML = `
    <h2>AML, Sanctions Screening &amp; Fraud Controls</h2>
    <div class="card">
      <h3>Screening Decisions (${decisions.items.length})</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Decision ID</th><th>Origin</th><th>Decision</th><th>Reason Code</th><th>Override Status</th><th>Action</th></tr></thead>
          <tbody>${
            decisions.items
              .map((d) => {
                const isPartnerHardStop = d.origin === "funding_partner" && d.decision === "block";
                return `<tr>
                  <td class="mono">${esc(d.id)}</td>
                  <td><span class="badge ${isPartnerHardStop ? "danger" : ""}">${esc(d.origin)}</span></td>
                  <td>${esc(d.decision)}</td>
                  <td>${esc(d.reason_code)}</td>
                  <td>${
                    d.overridden_by
                      ? `Overridden by ${esc(d.overridden_by)}`
                      : isPartnerHardStop
                        ? "<strong>Hard Stop (Non-Overridable)</strong>"
                        : "-"
                  }</td>
                  <td>${
                    d.overridable && !d.overridden_by && can("aml_override")
                      ? `<button class="btn small primary" data-action="override" data-id="${esc(d.id)}">Override (Step-Up)</button>`
                      : `<button class="btn small" disabled>${isPartnerHardStop ? "Blocked" : d.overridden_by ? "Overridden" : !can("aml_override") ? "No Access" : "N/A"}</button>`
                  }</td>
                </tr>`;
              })
              .join("") || '<tr><td colspan="6" class="muted">No screening decisions.</td></tr>'
          }</tbody>
        </table>
      </div>
    </div>
    <div class="grid-2">
      <div class="card">
        <h3>Fraud Holds Queue (${holds.items.length})</h3>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Kind</th><th style="text-align:right">Amount</th><th>Currency</th><th>Status</th><th>Expires</th><th>Action</th></tr></thead>
            <tbody>${
              holds.items
                .map(
                  (h, idx) => `<tr>
                    <td>${esc(h.kind)}</td>
                    <td class="mono" style="text-align:right">${fmtAmount(h.amount, h.currency)}</td>
                    <td class="mono">${esc(h.currency)}</td>
                    <td><span class="badge ${h.status === "released" ? "ok" : "warn"}">${esc(h.status)}</span></td>
                    <td>${fmtDateTime(h.expires_at)}</td>
                    <td style="white-space:nowrap;">
                      <button class="btn small" data-action="inspect-hold" data-idx="${idx}">Inspect</button>
                      ${
                        h.status === "active" && can("hold_release") && h.account_id
                          ? `<button class="btn small primary" data-action="release-aml-hold" data-account-id="${esc(h.account_id)}" data-hold-id="${esc(h.id)}">Release (Step-Up)</button>`
                          : ""
                      }
                    </td>
                  </tr>`,
                )
                .join("") || '<tr><td colspan="6" class="muted">No holds.</td></tr>'
            }</tbody>
          </table>
        </div>
      </div>
      <div class="card">
        <h3>Active Freezes Register (${freezes.items.length})</h3>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Account</th><th>Scope</th><th>Reason</th><th>Requested By</th><th>Expires</th><th>Action</th></tr></thead>
            <tbody>${
              freezes.items
                .map(
                  (fr) => `<tr>
                    <td>${accountLink(fr.account_id)}</td>
                    <td><span class="badge danger">${esc(fr.scope)}</span></td>
                    <td>${esc(fr.reason)}</td>
                    <td>${esc(fr.requested_by)}</td>
                    <td>${fmtDateTime(fr.expires_at)}</td>
                    <td>${
                      can("account_unfreeze")
                        ? `<button class="btn small primary" data-action="unfreeze-from-register" data-account-id="${esc(fr.account_id)}">Unfreeze (Step-Up)</button>`
                        : `<span class="muted small">Checker required</span>`
                    }</td>
                  </tr>`,
                )
                .join("") || '<tr><td colspan="6" class="muted">No active freezes.</td></tr>'
            }</tbody>
          </table>
        </div>
      </div>
    </div>
    <div class="card">
      <h3>Fraud Rules &amp; Controls</h3>
        ${
          settings.items.length === 0
            ? '<p class="badge warn">Controls are inert until configured.</p>'
            : `<pre class="json">${esc(JSON.stringify(settings.items, null, 2))}</pre>`
        }
        ${
          can("fraud_settings_write")
            ? `<div class="form-row" style="margin-top:0.75rem">
                 <label>Setting
                   <select id="fraud-setting-key">
                     <option value="hold_expiry_hours">hold_expiry_hours</option>
                     <option value="first_time_beneficiary_hold">first_time_beneficiary_hold</option>
                     <option value="velocity_max_payments_per_day">velocity_max_payments_per_day</option>
                     <option value="unusual_amount_thresholds">unusual_amount_thresholds</option>
                   </select>
                 </label>
                 <label>JSON Value <input id="fraud-setting-val" type="text" placeholder="e.g. 48 or true" style="width:160px" /></label>
                 <button id="btn-save-fraud-setting" class="btn primary small">Save (Step-Up)</button>
               </div>`
            : `<p class="muted small">Read-only view for your role.</p>`
        }
    </div>
  `;

  container.querySelectorAll("[data-action='inspect-hold']").forEach((btn) => {
    btn.addEventListener("click", () => {
      const h = holds.items[Number(btn.dataset.idx)];
      if (h) navigateTo("aml", { type: "hold", id: h.id, data: h });
    });
  });

  container.querySelectorAll("[data-action='release-aml-hold']").forEach((btn) => {
    btn.addEventListener("click", async () => {
      if (!confirm("Release this active hold? (Requires Step-Up MFA)")) return;
      try {
        await apiFetch(
          `/api/v1/accounts/${encodeURIComponent(btn.dataset.accountId)}/holds/${encodeURIComponent(btn.dataset.holdId)}/release`,
          { method: "POST", idempotent: true, body: JSON.stringify({}) },
        );
        showBanner("Hold released.", "info");
        await renderCurrentTab();
      } catch (e) {
        showBanner(e.message);
      }
    });
  });

  container.querySelectorAll("[data-action='unfreeze-from-register']").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const reason = prompt("Reason for unfreezing account:");
      if (!reason) return;
      try {
        await apiFetch(`/api/v1/accounts/${encodeURIComponent(btn.dataset.accountId)}/unfreeze`, {
          method: "POST",
          body: JSON.stringify({ reason }),
        });
        showBanner("Account unfrozen.", "info");
        await renderCurrentTab();
      } catch (e) {
        showBanner(e.message);
      }
    });
  });

  $("#btn-save-fraud-setting")?.addEventListener("click", async () => {
    const key = $("#fraud-setting-key").value;
    let value;
    try {
      value = JSON.parse($("#fraud-setting-val").value);
    } catch {
      return showBanner("Enter a valid JSON value (e.g. 48, true, or {\"USD\":\"5000\"}).");
    }
    try {
      await apiFetch(`/api/v1/fraud/settings/${encodeURIComponent(key)}`, {
        method: "PUT",
        body: JSON.stringify({ value }),
      });
      showBanner(`Fraud setting '${key}' updated and audited.`, "info");
      await renderCurrentTab();
    } catch (e) {
      showBanner(e.message);
    }
  });

  container.querySelectorAll("[data-action='override']").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const reason = prompt("Mandatory justification for screening override:");
      if (!reason) return;
      try {
        await apiFetch(`/api/v1/aml/screening-decisions/${btn.dataset.id}/override`, {
          method: "POST",
          body: JSON.stringify({ reason }),
        });
        showBanner("Screening block overridden and audited.", "info");
        await renderCurrentTab();
      } catch (e) {
        showBanner(e.message);
      }
    });
  });
}

async function renderAudit(container) {
  const af = state.filters.audit;
  const auditQs = new URLSearchParams({ limit: "50" });
  if (af.action) auditQs.set("action", af.action);
  if (af.actor) auditQs.set("actor", af.actor);

  const [audit, changes, disputes, claims, deadLetters] = await Promise.all([
    apiFetch(`/api/v1/audit-trail?${auditQs.toString()}`),
    apiFetch("/api/v1/change-authority/requests?limit=50"),
    apiFetch("/api/v1/disputes?limit=25"),
    apiFetch("/api/v1/reimbursement/claims?limit=25"),
    apiFetch("/api/v1/ops/dead-letters?limit=50").catch(() => ({ items: [] })),
  ]);
  const auditItems = [...audit.items];
  let auditNextCursor = audit.next_cursor ?? null;

  const renderAuditRows = (list) =>
    list
      .map(
        (e, idx) => `<tr>
                  <td class="small">${fmtDateTime(e.occurred_at)}</td>
                  <td>${esc(e.actor)}</td>
                  <td><span class="badge">${esc(e.action)}</span></td>
                  <td>${entityLink(e.entity_type, e.entity_id)}</td>
                  <td>${esc(e.reason ?? "-")}</td>
                  <td><button class="btn small" data-action="inspect-audit" data-idx="${idx}">Inspect</button></td>
                </tr>`,
      )
      .join("") || '<tr><td colspan="6" class="muted">No audit entries.</td></tr>';

  const today = new Date().toISOString().slice(0, 10);
  container.innerHTML = `
    <h2>Audit Trail &amp; Governance</h2>
    ${
      can("audit_export")
        ? `<div class="card">
             <h3>Export Audit Log (Signed SHA-256)</h3>
             <div class="form-row">
               <label>From <input id="exp-from" type="date" value="2026-01-01" /></label>
               <label>To <input id="exp-to" type="date" value="${today}" /></label>
               <label>Format <select id="exp-fmt"><option value="csv">CSV</option><option value="json">JSON</option></select></label>
               <button id="btn-export" class="btn primary small">Download Export</button>
             </div>
             <div id="export-status" class="small muted"></div>
           </div>`
        : ""
    }
    <div class="card">
      <h3>Dead-Letter Command Queue (${deadLetters.items.length})</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Command</th><th>Account</th><th>Error</th><th>Retries</th><th>Age</th><th>Owner</th><th>Status</th><th>Action</th></tr></thead>
          <tbody>${
            deadLetters.items
              .map(
                (d) => `<tr>
                  <td><span class="badge">${esc(d.command_type)}</span><div class="mono small muted">${esc(shortId(d.command_id))}</div></td>
                  <td>${d.account_id ? accountLink(d.account_id, shortId(d.account_id)) : "-"}</td>
                  <td class="small">${esc(d.error_reason)}</td>
                  <td class="mono">${esc(d.retry_count)}</td>
                  <td class="mono small">${esc(fmtAge(d.age_seconds))}</td>
                  <td>${esc(d.owner ?? "-")}</td>
                  <td><span class="badge ${d.status === "resolved" ? "ok" : d.status === "acknowledged" ? "warn" : "danger"}">${esc(d.status)}</span></td>
                  <td style="white-space:nowrap;">${
                    d.status !== "resolved" && can("dead_letter_resolve")
                      ? `${
                          d.status === "open"
                            ? `<button class="btn small" data-dlq-action="acknowledge" data-id="${esc(d.id)}">Ack</button>`
                            : ""
                        }
                         <button class="btn small primary" data-dlq-action="resolve" data-id="${esc(d.id)}">Resolve (Step-Up)</button>`
                      : `<span class="muted small">${d.status === "resolved" ? esc(d.resolved_by ?? "Resolved") : "Read-only"}</span>`
                  }</td>
                </tr>`,
              )
              .join("") || '<tr><td colspan="8" class="muted">No dead-lettered commands.</td></tr>'
          }</tbody>
        </table>
      </div>
    </div>
    <div class="card">
      <h3>Change Authority Requests (${changes.items.length})</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>ID</th><th>Class</th><th>Maker</th><th>Status</th><th>Why</th><th>Action</th></tr></thead>
          <tbody>${
            changes.items
              .map(
                (c) => `<tr>
                  <td class="mono">${esc(c.id)}</td>
                  <td>${esc(c.change_class)}</td>
                  <td>${esc(c.maker)}</td>
                  <td><span class="badge">${esc(c.status)}</span></td>
                  <td>${esc(c.why)}</td>
                  <td>${
                    c.status === "pending" && can("change_approve")
                      ? `<button class="btn primary small" data-action="approve-change" data-id="${esc(c.id)}">Approve (Step-Up)</button>`
                      : c.status === "pending"
                        ? `<span class="muted small">Approval required</span>`
                        : "-"
                  }</td>
                </tr>`,
              )
              .join("") || '<tr><td colspan="6" class="muted">No change requests.</td></tr>'
          }</tbody>
        </table>
      </div>
    </div>
    <div class="grid-2">
      <div class="card">
        <h3>Disputes Queue (${disputes.items.length})</h3>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Account</th><th style="text-align:right">Amount</th><th>Currency</th><th>Status</th><th>Reason</th></tr></thead>
            <tbody>${
              disputes.items
                .map(
                  (d) => `<tr>
                    <td>${accountLink(d.account_id)}</td>
                    <td class="mono" style="text-align:right">${fmtAmount(d.amount, d.currency)}</td>
                    <td class="mono">${esc(d.currency)}</td>
                    <td>${esc(d.status)}</td>
                    <td>${esc(d.reason)}</td>
                  </tr>`,
                )
                .join("") || '<tr><td colspan="5" class="muted">No open disputes.</td></tr>'
            }</tbody>
          </table>
        </div>
      </div>
      <div class="card">
        <h3>Reimbursement Claims (${claims.items.length})</h3>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Market</th><th style="text-align:right">Amount</th><th>Currency</th><th>Status</th><th>Raised By</th></tr></thead>
            <tbody>${
              claims.items
                .map(
                  (c) => `<tr>
                    <td>${esc(c.market)}</td>
                    <td class="mono" style="text-align:right">${fmtAmount(c.amount_claimed, c.currency)}</td>
                    <td class="mono">${esc(c.currency)}</td>
                    <td>${esc(c.status)}</td>
                    <td>${esc(c.raised_by)}</td>
                  </tr>`,
                )
                .join("") || '<tr><td colspan="5" class="muted">No reimbursement claims.</td></tr>'
            }</tbody>
          </table>
        </div>
      </div>
    </div>
    <div class="card">
      <div class="form-row" style="margin-bottom:0.75rem">
        <label>Action <input id="audit-filter-action" type="text" value="${esc(af.action)}" placeholder="e.g. account_frozen" style="width:170px" /></label>
        <label>Actor <input id="audit-filter-actor" type="text" value="${esc(af.actor)}" placeholder="e.g. ops-1" style="width:150px" /></label>
        <button id="audit-filter-apply" class="btn small primary">Filter</button>
        <button id="audit-filter-clear" class="btn small">Reset</button>
      </div>
      <h3>Audit Trail (<span id="audit-count">${auditItems.length}</span>)</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>When</th><th>Actor</th><th>Action</th><th>Entity</th><th>Reason</th><th>Action</th></tr></thead>
          <tbody id="audit-tbody">${renderAuditRows(auditItems)}</tbody>
        </table>
      </div>
      <div style="margin-top:0.75rem" id="audit-more-wrap">${
        auditNextCursor ? `<button id="audit-load-more" class="btn small">Load More</button>` : ""
      }</div>
    </div>
  `;

  const bindAuditInspect = () => {
    container.querySelectorAll("[data-action='inspect-audit']").forEach((btn) => {
      btn.addEventListener("click", () => {
        const e = auditItems[Number(btn.dataset.idx)];
        if (e) navigateTo("audit", { type: "audit", id: e.id, data: e, parentTab: "audit" });
      });
    });
  };
  bindAuditInspect();

  container.querySelectorAll("[data-dlq-action]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const action = btn.dataset.dlqAction;
      const note = prompt(`Resolution note for ${action} (optional):`) ?? "";
      try {
        await apiFetch(`/api/v1/ops/dead-letters/${encodeURIComponent(btn.dataset.id)}/resolve`, {
          method: "POST",
          body: JSON.stringify({ action, note: note.trim() || undefined }),
        });
        showBanner(`Dead letter ${action}d.`, "info");
        await renderCurrentTab();
      } catch (e) {
        showBanner(e.message);
      }
    });
  });

  $("#audit-filter-apply")?.addEventListener("click", async () => {
    state.filters.audit = {
      action: $("#audit-filter-action").value.trim(),
      actor: $("#audit-filter-actor").value.trim(),
    };
    await renderAudit(container);
  });
  $("#audit-filter-clear")?.addEventListener("click", async () => {
    state.filters.audit = { action: "", actor: "" };
    await renderAudit(container);
  });

  const bindAuditLoadMore = () => {
    $("#audit-load-more")?.addEventListener("click", async () => {
      if (!auditNextCursor) return;
      const moreQs = new URLSearchParams(auditQs);
      moreQs.set("cursor", auditNextCursor);
      try {
        const more = await apiFetch(`/api/v1/audit-trail?${moreQs.toString()}`);
        auditItems.push(...more.items);
        auditNextCursor = more.next_cursor ?? null;
        $("#audit-tbody").innerHTML = renderAuditRows(auditItems);
        $("#audit-count").textContent = String(auditItems.length);
        $("#audit-more-wrap").innerHTML = auditNextCursor
          ? `<button id="audit-load-more" class="btn small">Load More</button>`
          : "";
        bindAuditInspect();
        bindAuditLoadMore();
      } catch (e) {
        showBanner(e.message);
      }
    });
  };
  bindAuditLoadMore();

  container.querySelectorAll("[data-action='approve-change']").forEach((btn) => {
    btn.addEventListener("click", async () => {
      try {
        await apiFetch(`/api/v1/change-authority/requests/${btn.dataset.id}/approve`, {
          method: "POST",
          body: JSON.stringify({}),
        });
        showBanner("Change request approved.", "info");
        await renderCurrentTab();
      } catch (e) {
        showBanner(e.message);
      }
    });
  });

  $("#btn-export")?.addEventListener("click", async () => {
    const from = $("#exp-from").value;
    const to = $("#exp-to").value;
    const fmt = $("#exp-fmt").value;
    try {
      // DOM-08: request raw bytes verbatim so JSON exports preserve exact X-Content-SHA256 digest.
      const out = await apiFetch(
        `/api/v1/audit-trail/export?format=${fmt}&from=${from}&to=${to}`,
        { raw: true },
      );
      const blob = new Blob([out.text], { type: fmt === "csv" ? "text/csv" : "application/json" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `audit-${from}-${to}.${fmt}`;
      a.click();
      URL.revokeObjectURL(url);
      $("#export-status").textContent = out.sha256 ? `Downloaded (SHA-256: ${out.sha256})` : "Downloaded.";
    } catch (e) {
      showBanner(e.message);
    }
  });
}

async function renderMigration(container) {
  container.innerHTML = `
    <h2>Migration Cut-Over Console</h2>
    <p class="muted">Restricted to <code>migration_admin</code>. Commit requires step-up MFA.</p>
    <div class="card">
      <h3>Run Batch Dry-Run / Commit</h3>
      <div class="form-row">
        <label>Batch ID <input id="mig-batch-id" type="text" placeholder="UUID" style="width:260px" /></label>
        <button id="btn-mig-dryrun" class="btn small">Run Dry-Run Parity Gate</button>
        <button id="btn-mig-commit" class="btn primary small">Commit Batch (Step-Up)</button>
      </div>
      <pre id="mig-output" class="json hidden"></pre>
    </div>
  `;

  async function callMig(action) {
    const id = $("#mig-batch-id").value.trim();
    if (!id) return showBanner("Enter a migration batch ID.");
    try {
      const res = await apiFetch(`/api/v1/migration/batches/${id}/${action}`, {
        method: "POST",
        body: JSON.stringify({}),
      });
      const out = $("#mig-output");
      out.textContent = JSON.stringify(res, null, 2);
      out.classList.remove("hidden");
      showBanner(`Migration ${action} completed.`, "info");
    } catch (e) {
      showBanner(e.message);
    }
  }

  $("#btn-mig-dryrun")?.addEventListener("click", () => callMig("dry-run"));
  $("#btn-mig-commit")?.addEventListener("click", () => callMig("commit"));
}

function renderSettingsPage(container) {
  const s = state.session;
  const crumbs = [{ label: "Account & Settings" }];
  const actions = s?.permissions?.actions ?? {};
  const actionRows = Object.entries(actions)
    .map(
      ([k, v]) =>
        `<tr><td class="mono">${esc(k)}</td><td><span class="badge ${v ? "ok" : ""}">${v ? "Allowed" : "Denied"}</span></td></tr>`,
    )
    .join("");
  container.innerHTML = `
    ${renderNavBar(crumbs)}
    <h2>Account &amp; Settings</h2>
    <div class="card">
      <h3>Signed-In Operator</h3>
      <div class="table-wrap">
        <table>
          <tbody>
            <tr><th>Principal</th><td><strong>${esc(s.principal)}</strong></td><th>Role</th><td><span class="badge">${esc(s.role)}</span> ${esc(s.role_label ?? "")}</td></tr>
            <tr><th>Active Tenant</th><td class="mono">${esc(s.tenant_key)}</td><th>Step-Up MFA</th><td><span class="badge ${s.step_up_active ? "ok" : "warn"}">${s.step_up_active ? "Verified (5 min)" : "Not verified"}</span></td></tr>
            <tr><th>Allowed Tabs</th><td colspan="3">${esc((s.permissions?.tabs ?? []).join(", "))}</td></tr>
          </tbody>
        </table>
      </div>
      <div class="form-row" style="margin-top:0.75rem;">
        <button id="settings-stepup-btn" class="btn primary small">Verify Step-Up MFA</button>
        <button id="settings-logout-btn" class="btn danger small">Log Out</button>
      </div>
    </div>
    <div class="card">
      <h3>Tenant Switch</h3>
      <div class="form-row">
        <label>Tenant Key <input id="settings-tenant-input" type="text" value="${esc(s.tenant_key)}" /></label>
        <button id="settings-tenant-btn" class="btn small">Switch Tenant</button>
      </div>
    </div>
    <div class="card">
      <h3>Role Permissions (${esc(s.role)})</h3>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Action</th><th>Access</th></tr></thead>
          <tbody>${actionRows || '<tr><td colspan="2" class="muted">No actions defined.</td></tr>'}</tbody>
        </table>
      </div>
    </div>
  `;
  bindNavBar(crumbs);
  $("#settings-stepup-btn")?.addEventListener("click", () => $("#stepup-btn")?.click());
  $("#settings-logout-btn")?.addEventListener("click", () => $("#logout-btn")?.click());
  $("#settings-tenant-btn")?.addEventListener("click", async () => {
    const val = $("#settings-tenant-input").value.trim();
    if (!val) return;
    $("#tenant-switch-input").value = val;
    $("#tenant-switch-btn")?.click();
  });
}

async function renderCurrentTab() {
  clearBanner();
  const container = $("#content");
  if (!state.session) return;
  document.querySelectorAll(".nav-btn").forEach((b) => {
    b.classList.toggle("active", b.dataset.tab === state.tab);
  });
  try {
    if (state.view?.type === "account") await renderAccountDetailPage(container, state.view.id);
    else if (state.view?.type === "settings") renderSettingsPage(container);
    else if (state.view?.type === "movement") renderMovementDetailPage(container, state.view);
    else if (state.view?.type === "payment") await renderPaymentDetailPage(container, state.view);
    else if (state.view?.type === "hold") renderHoldDetailPage(container, state.view);
    else if (state.view?.type === "audit") renderAuditDetailPage(container, state.view);
    else if (state.tab === "accounts") await renderAccounts(container);
    else if (state.tab === "payments") await renderPayments(container);
    else if (state.tab === "aml") await renderAml(container);
    else if (state.tab === "audit") await renderAudit(container);
    else if (state.tab === "migration") await renderMigration(container);
  } catch (e) {
    showBanner(e.message);
  }
}

async function boot() {
  const s = await apiFetch("/api/auth/session");
  state.session = s.authenticated ? s : null;
  renderSessionChrome();
  if (state.session) {
    const parsed = parseRouteHash(window.location.hash);
    if (parsed) {
      state.tab = parsed.tab;
      state.view = parsed.view;
    }
    window.history.replaceState(
      { tab: state.tab, view: state.view },
      "",
      routeHash(state.tab, state.view),
    );
    await renderCurrentTab();
  }
}

$("#login-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  $("#login-error").textContent = "";
  try {
    const s = await apiFetch("/api/auth/login", {
      method: "POST",
      body: JSON.stringify({
        principal: $("#login-principal").value,
        tenant_key: $("#login-tenant").value,
        role: $("#login-role").value,
      }),
    });
    state.session = s;
    renderSessionChrome();
    await renderCurrentTab();
  } catch (e) {
    $("#login-error").textContent = e.message;
  }
});

$("#logout-btn").addEventListener("click", async () => {
  await apiFetch("/api/auth/logout", { method: "POST" });
  state.session = null;
  state.view = null;
  state.history = [];
  state.selectedAccountId = null;
  renderSessionChrome();
});

$("#topbar-logout-btn")?.addEventListener("click", () => $("#logout-btn").click());
$("#settings-btn")?.addEventListener("click", () => navigateTo(state.tab, { type: "settings", id: "me" }));
$("#topbar-account-btn")?.addEventListener("click", () => navigateTo(state.tab, { type: "settings", id: "me" }));

$("#stepup-btn").addEventListener("click", async () => {
  const code = prompt("Enter 6-digit MFA code for step-up verification (any value in dev mode):");
  if (code === null) return;
  try {
    state.session = await apiFetch("/api/auth/step-up", {
      method: "POST",
      body: JSON.stringify({ code }),
    });
    renderSessionChrome();
    showBanner("Step-up MFA verified for 5 minutes.", "info");
  } catch (e) {
    showBanner(e.message);
  }
});

$("#tenant-switch-btn").addEventListener("click", async () => {
  try {
    state.session = await apiFetch("/api/auth/tenant", {
      method: "POST",
      body: JSON.stringify({ tenant_key: $("#tenant-switch-input").value }),
    });
    // SEC-06: clear all cached view/detail payloads, filters, and navigation history on tenant switch.
    state.view = null;
    state.history = [];
    state.selectedAccountId = null;
    state.selectedPaymentId = null;
    state.filters = {
      accounts: { status: "", identifier: "" },
      payments: { status: "", overdue_only: false, held_only: false },
      audit: { action: "", actor: "" },
    };
    window.history.replaceState({ tab: state.tab, view: null }, "", routeHash(state.tab, null));
    renderSessionChrome();
    await renderCurrentTab();
  } catch (e) {
    showBanner(e.message);
  }
});

$("#refresh-btn").addEventListener("click", () => renderCurrentTab());

document.querySelectorAll(".nav-btn").forEach((btn) => {
  btn.addEventListener("click", () => {
    navigateTo(btn.dataset.tab, null);
  });
});

boot();
