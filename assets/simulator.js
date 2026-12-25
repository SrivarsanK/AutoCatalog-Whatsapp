(() => {
  "use strict";

  const state = {
    sessionId: `web-${Math.random().toString(36).slice(2, 10)}`,
    replyMode: "text_card",
    lang: "en",
    adminToken: "",
    adminWritable: false,
    liveModeAllowed: false,
    activeTab: "simulator",
    inventory: [],
    pendingDeleteSku: null,
    productDraftRevision: 0,
    clearFlags: {
      waToken: false,
      appSecret: false,
      verifyToken: false,
      aiKey: false,
    },
    aiActive: false,
    aiModel: "gemini-2.5-flash",
  };

  const els = {
    shopTitle: document.getElementById("shopTitle"),
    waShopName: document.getElementById("waShopName"),
    waAvatar: document.getElementById("waAvatar"),
    waStatusLine: document.getElementById("waStatusLine"),
    transportBadge: document.getElementById("transportBadge"),
    catalogCountBadge: document.getElementById("catalogCountBadge"),
    aiStatusBadge: document.getElementById("aiStatusBadge"),
    healthBadge: document.getElementById("healthBadge"),
    adminAuthBar: document.getElementById("adminAuthBar"),
    adminAuthForm: document.getElementById("adminAuthForm"),
    adminTokenInput: document.getElementById("adminTokenInput"),
    demoReadOnlyBar: document.getElementById("demoReadOnlyBar"),

    // Simulator
    catalogMeta: document.getElementById("catalogMeta"),
    catalogList: document.getElementById("catalogList"),
    customCsvInput: document.getElementById("customCsvInput"),
    clearCsvBtn: document.getElementById("clearCsvBtn"),
    chatThread: document.getElementById("chatThread"),
    chatForm: document.getElementById("chatForm"),
    messageInput: document.getElementById("messageInput"),
    sendBtn: document.getElementById("sendBtn"),
    resetChatBtn: document.getElementById("resetChatBtn"),

    // WhatsApp Setup
    waLivePill: document.getElementById("waLivePill"),
    modeSimBtn: document.getElementById("modeSimBtn"),
    modeLiveBtn: document.getElementById("modeLiveBtn"),
    waReadinessList: document.getElementById("waReadinessList"),
    waPersistenceNote: document.getElementById("waPersistenceNote"),
    waModeFeedback: document.getElementById("waModeFeedback"),
    webhookUrlInput: document.getElementById("webhookUrlInput"),
    copyWebhookBtn: document.getElementById("copyWebhookBtn"),
    waSettingsForm: document.getElementById("waSettingsForm"),
    waPhoneId: document.getElementById("waPhoneId"),
    waApiVersion: document.getElementById("waApiVersion"),
    waToken: document.getElementById("waToken"),
    waTokenStatus: document.getElementById("waTokenStatus"),
    clearWaTokenBtn: document.getElementById("clearWaTokenBtn"),
    waAppSecret: document.getElementById("waAppSecret"),
    waAppSecretStatus: document.getElementById("waAppSecretStatus"),
    clearAppSecretBtn: document.getElementById("clearAppSecretBtn"),
    waVerifyToken: document.getElementById("waVerifyToken"),
    waVerifyTokenStatus: document.getElementById("waVerifyTokenStatus"),
    clearVerifyTokenBtn: document.getElementById("clearVerifyTokenBtn"),
    waCatalogId: document.getElementById("waCatalogId"),
    waShopNameInput: document.getElementById("waShopNameInput"),
    waSupportContact: document.getElementById("waSupportContact"),
    waAdminPhone: document.getElementById("waAdminPhone"),
    saveWaSettingsBtn: document.getElementById("saveWaSettingsBtn"),
    waSaveFeedback: document.getElementById("waSaveFeedback"),
    waTestSendForm: document.getElementById("waTestSendForm"),
    waTestRecipient: document.getElementById("waTestRecipient"),
    waTestMessage: document.getElementById("waTestMessage"),
    waVerifyOnlyBtn: document.getElementById("waVerifyOnlyBtn"),
    waTestSendBtn: document.getElementById("waTestSendBtn"),
    waLastTestMeta: document.getElementById("waLastTestMeta"),
    waTestResultBox: document.getElementById("waTestResultBox"),
    waTestResultTitle: document.getElementById("waTestResultTitle"),
    waTestResultStatus: document.getElementById("waTestResultStatus"),
    waTestResultSummary: document.getElementById("waTestResultSummary"),
    waTestResultJson: document.getElementById("waTestResultJson"),

    // Catalog Manager
    catalogSourceBadge: document.getElementById("catalogSourceBadge"),
    sheetSyncForm: document.getElementById("sheetSyncForm"),
    sheetUrlInput: document.getElementById("sheetUrlInput"),
    syncSheetBtn: document.getElementById("syncSheetBtn"),
    refreshSheetBtn: document.getElementById("refreshSheetBtn"),
    sheetSyncFeedback: document.getElementById("sheetSyncFeedback"),
    toggleCsvImportBtn: document.getElementById("toggleCsvImportBtn"),
    exportMetaCsvBtn: document.getElementById("exportMetaCsvBtn"),
    exportSheetCsvBtn: document.getElementById("exportSheetCsvBtn"),
    csvImportDrawer: document.getElementById("csvImportDrawer"),
    csvFileInput: document.getElementById("csvFileInput"),
    csvImportMode: document.getElementById("csvImportMode"),
    bulkCsvTextarea: document.getElementById("bulkCsvTextarea"),
    runCsvImportBtn: document.getElementById("runCsvImportBtn"),
    cancelCsvImportBtn: document.getElementById("cancelCsvImportBtn"),
    csvImportFeedback: document.getElementById("csvImportFeedback"),
    catalogTableMeta: document.getElementById("catalogTableMeta"),
    catalogFilterInput: document.getElementById("catalogFilterInput"),
    inventoryTableBody: document.getElementById("inventoryTableBody"),
    productFormTitle: document.getElementById("productFormTitle"),
    cancelEditProductBtn: document.getElementById("cancelEditProductBtn"),
    productEditorForm: document.getElementById("productEditorForm"),
    editingOriginalSku: document.getElementById("editingOriginalSku"),
    prodSku: document.getElementById("prodSku"),
    prodCategory: document.getElementById("prodCategory"),
    prodName: document.getElementById("prodName"),
    prodPrice: document.getElementById("prodPrice"),
    prodCurrency: document.getElementById("prodCurrency"),
    prodStock: document.getElementById("prodStock"),
    prodKeywords: document.getElementById("prodKeywords"),
    prodDescription: document.getElementById("prodDescription"),
    prodImageUrl: document.getElementById("prodImageUrl"),
    prodUpiLink: document.getElementById("prodUpiLink"),
    saveProductBtn: document.getElementById("saveProductBtn"),
    productSaveFeedback: document.getElementById("productSaveFeedback"),

    // AI Assistant
    aiConfigPill: document.getElementById("aiConfigPill"),
    aiSettingsForm: document.getElementById("aiSettingsForm"),
    aiEnabledToggle: document.getElementById("aiEnabledToggle"),
    aiApiKeyInput: document.getElementById("aiApiKeyInput"),
    aiKeyStatus: document.getElementById("aiKeyStatus"),
    clearAiKeyBtn: document.getElementById("clearAiKeyBtn"),
    aiModelSelect: document.getElementById("aiModelSelect"),
    aiMaxRecsSelect: document.getElementById("aiMaxRecsSelect"),
    aiPersonaInput: document.getElementById("aiPersonaInput"),
    saveAiSettingsBtn: document.getElementById("saveAiSettingsBtn"),
    aiSaveFeedback: document.getElementById("aiSaveFeedback"),
    aiTestForm: document.getElementById("aiTestForm"),
    aiTestQuery: document.getElementById("aiTestQuery"),
    aiTestLang: document.getElementById("aiTestLang"),
    runAiTestBtn: document.getElementById("runAiTestBtn"),
    aiLastStatusNote: document.getElementById("aiLastStatusNote"),
    aiTestResultBox: document.getElementById("aiTestResultBox"),
    aiTestResultTitle: document.getElementById("aiTestResultTitle"),
    aiTestResultBadge: document.getElementById("aiTestResultBadge"),
    aiTestReplyPreview: document.getElementById("aiTestReplyPreview"),
    aiTestSkuChips: document.getElementById("aiTestSkuChips"),
    aiTestResultJson: document.getElementById("aiTestResultJson"),
  };

  function apiHeaders(extra = {}) {
    const headers = Object.assign({ Accept: "application/json" }, extra);
    if (state.adminToken) {
      headers["X-Admin-Token"] = state.adminToken;
    }
    return headers;
  }

  async function apiJson(url, options = {}) {
    const opts = Object.assign({}, options);
    opts.headers = apiHeaders(options.headers || {});
    const response = await fetch(url, opts);
    let data = {};
    try {
      data = await response.json();
    } catch (_err) {
      data = {};
    }
    if (response.status === 401 || (response.status === 403 && data.auth_required)) {
      if (data.token_configured !== false) {
        els.adminAuthBar.classList.remove("hidden");
      } else {
        els.demoReadOnlyBar.classList.remove("hidden");
      }
    }
    return { ok: response.ok, status: response.status, data };
  }

  function setFeedback(el, message, kind = "") {
    if (!el) return;
    el.textContent = message || "";
    el.className = "feedback-line";
    if (kind === "ok") el.classList.add("ok");
    if (kind === "err") el.classList.add("err");
  }

  function formatProductPrice(price, currency) {
    if (price == null || !Number.isFinite(Number(price))) {
      return "—";
    }
    const num = Number(price);
    const code = String(currency || "INR").trim().toUpperCase();
    const symbolMap = {
      "": "₹",
      INR: "₹",
      RS: "₹",
      "RS.": "₹",
      USD: "$",
      EUR: "€",
      GBP: "£",
    };
    const symbol = Object.prototype.hasOwnProperty.call(symbolMap, code)
      ? symbolMap[code]
      : `${code} `;
    const formatted =
      Math.abs(num - Math.round(num)) < 1e-6 ? String(Math.round(num)) : num.toFixed(2);
    return `${symbol}${formatted}`;
  }

  function formatTimestamp(unixSecs) {
    if (!unixSecs) return "";
    try {
      return new Date(Number(unixSecs) * 1000).toLocaleString();
    } catch (_err) {
      return "";
    }
  }

  function formatSourceLabel(source) {
    switch (source) {
      case "google_sheet":
        return "Google Sheet";
      case "sqlite_managed":
        return "SQLite Catalog";
      case "remote_csv":
        return "Remote CSV";
      default:
        return "Bundled Sample";
    }
  }

  function updateShopBranding(shopName) {
    const clean = (shopName || "AutoCatalog Store").trim();
    els.shopTitle.textContent = clean;
    els.waShopName.textContent = clean;
    els.waAvatar.textContent = clean.slice(0, 1).toUpperCase() || "A";
  }

  function updateStatusLine() {
    const modeLabel =
      state.replyMode === "native_meta" ? "Native Meta Catalog" : "Zero-Setup Cards";
    const aiLabel = state.aiActive ? `AI: ${state.aiModel}` : "Keyword Search";
    els.waStatusLine.textContent = `WhatsApp Cloud API v22.0 • ${modeLabel} • ${state.lang.toUpperCase()} • ${aiLabel}`;

    document.querySelectorAll("[data-lang]").forEach((btn) => {
      btn.classList.toggle("active", btn.getAttribute("data-lang") === state.lang);
    });
  }

  // -------------------------------------------------------------------------
  // Tab Switching
  // -------------------------------------------------------------------------
  function switchStudioTab(target) {
    state.activeTab = target;
    document.querySelectorAll("[data-studio-tab]").forEach((btn) => {
      const active = btn.getAttribute("data-studio-tab") === target;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-selected", String(active));
    });
    const panels = {
      simulator: document.getElementById("panelSimulator"),
      whatsapp: document.getElementById("panelWhatsapp"),
      catalog: document.getElementById("panelCatalog"),
      ai: document.getElementById("panelAi"),
    };
    Object.keys(panels).forEach((key) => {
      panels[key].classList.toggle("active", key === target);
    });
  }

  document.querySelectorAll("[data-studio-tab]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.getAttribute("data-studio-tab");
      if (target) switchStudioTab(target);
    });
  });

  // -------------------------------------------------------------------------
  // Chat Simulator
  // -------------------------------------------------------------------------
  function appendSystemNote(text) {
    const note = document.createElement("div");
    note.className = "bubble bubble-system";
    note.textContent = text;
    els.chatThread.appendChild(note);
    els.chatThread.scrollTop = els.chatThread.scrollHeight;
  }

  function appendUserBubble(text) {
    const div = document.createElement("div");
    div.className = "bubble bubble-user";
    div.textContent = text;
    els.chatThread.appendChild(div);
    els.chatThread.scrollTop = els.chatThread.scrollHeight;
  }

  function renderWhatsAppFormattedText(container, text) {
    const parts = String(text).split(/(\*[^*\n]+\*)/g);
    for (const part of parts) {
      if (part.startsWith("*") && part.endsWith("*") && part.length > 2) {
        const strong = document.createElement("strong");
        strong.textContent = part.slice(1, -1);
        container.appendChild(strong);
      } else {
        container.appendChild(document.createTextNode(part));
      }
    }
  }

  function appendBotReply(item, metaInfo) {
    const div = document.createElement("div");
    div.className = "bubble bubble-bot";

    const reply = item.reply || {};
    if (reply.kind === "text") {
      renderWhatsAppFormattedText(div, reply.body || "");
    } else if (reply.kind === "image_card") {
      const card = document.createElement("div");
      card.className = "meta-card";
      const label = document.createElement("div");
      label.className = "meta-card-title";
      label.textContent = `WhatsApp Image Card (${reply.image_url || ""})`;
      card.appendChild(label);
      const caption = document.createElement("div");
      renderWhatsAppFormattedText(caption, reply.caption || "");
      card.appendChild(caption);
      div.appendChild(card);
    } else if (reply.kind === "single_product") {
      const card = document.createElement("div");
      card.className = "meta-card";
      const title = document.createElement("div");
      title.className = "meta-card-title";
      title.textContent = "Meta Interactive Product Card";
      card.appendChild(title);
      const body = document.createElement("div");
      body.textContent = `${reply.body_text || ""} SKU: ${reply.sku || ""} (Catalog: ${reply.catalog_id || ""})`;
      card.appendChild(body);
      div.appendChild(card);
    } else if (reply.kind === "product_list") {
      const card = document.createElement("div");
      card.className = "meta-card";
      const title = document.createElement("div");
      title.className = "meta-card-title";
      title.textContent = `${reply.header_text || "Catalog"} (${reply.section_title || "Results"})`;
      card.appendChild(title);
      const sub = document.createElement("div");
      sub.textContent = reply.body_text || "";
      card.appendChild(sub);
      const ul = document.createElement("ul");
      ul.className = "meta-sku-list";
      for (const sku of reply.skus || []) {
        const li = document.createElement("li");
        li.textContent = sku;
        ul.appendChild(li);
      }
      card.appendChild(ul);
      div.appendChild(card);
    }

    if (metaInfo) {
      const meta = document.createElement("div");
      meta.className = "bubble-meta";
      if (metaInfo.ai_used) {
        meta.textContent = `AI Grounded (${metaInfo.ai_model || "gemini-2.5-flash"}) • ${metaInfo.matched_count} verified SKU(s)`;
      } else if (metaInfo.ai_fallback_reason) {
        meta.textContent = `Deterministic fallback (${metaInfo.ai_fallback_reason})`;
      } else {
        meta.textContent = `Deterministic search • ${metaInfo.matched_count} match(es)`;
      }
      div.appendChild(meta);
    }

    const details = document.createElement("details");
    details.className = "json-details";
    const summary = document.createElement("summary");
    summary.textContent = "Inspect Meta Cloud API v22.0 JSON";
    details.appendChild(summary);
    const pre = document.createElement("pre");
    pre.textContent = JSON.stringify(item.meta_wire_json, null, 2);
    details.appendChild(pre);
    div.appendChild(details);

    els.chatThread.appendChild(div);
    els.chatThread.scrollTop = els.chatThread.scrollHeight;
  }

  async function sendMessage(text) {
    const trimmed = String(text || "").trim();
    if (!trimmed) return;

    const requestSessionId = state.sessionId;
    appendUserBubble(trimmed);
    els.sendBtn.disabled = true;

    try {
      const customCsv = els.customCsvInput.value.trim();
      const response = await fetch("/api/simulate", {
        method: "POST",
        headers: apiHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify({
          session_id: requestSessionId,
          message: trimmed,
          reply_mode: state.replyMode,
          custom_csv: customCsv || null,
        }),
      });

      const data = await response.json();
      if (state.sessionId !== requestSessionId) return;

      if (!response.ok) {
        appendSystemNote(`Error: ${data.error || response.statusText}`);
        return;
      }

      if (data.language) {
        state.lang = data.language;
        updateStatusLine();
      }

      if (data.rate_limited) {
        appendSystemNote("Per-sender rate limit reached for this session.");
        return;
      }

      const replies = data.replies || [];
      replies.forEach((item, idx) => {
        const meta = idx === replies.length - 1 ? data : null;
        appendBotReply(item, meta);
      });
    } catch (err) {
      if (state.sessionId !== requestSessionId) return;
      appendSystemNote(`Network error: ${err.message}`);
    } finally {
      if (state.sessionId === requestSessionId) {
        els.sendBtn.disabled = false;
        els.messageInput.focus();
      }
    }
  }

  function renderSimulatorCatalog(items, totalItems) {
    els.catalogMeta.textContent = `${totalItems} products active. Click any product to query its SKU.`;
    els.catalogList.textContent = "";

    for (const item of items || []) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "catalog-item";
      btn.addEventListener("click", () => sendMessage(item.sku || item.name));

      const left = document.createElement("div");
      const nameSpan = document.createElement("span");
      nameSpan.className = "catalog-item-name";
      nameSpan.textContent = item.name;
      const subSpan = document.createElement("span");
      subSpan.className = "catalog-item-sub";
      subSpan.textContent = `${item.sku}${item.category ? ` • ${item.category}` : ""}`;
      left.appendChild(nameSpan);
      left.appendChild(subSpan);

      const priceSpan = document.createElement("span");
      priceSpan.className = "catalog-item-price";
      priceSpan.textContent = formatProductPrice(item.price, item.currency);

      btn.appendChild(left);
      btn.appendChild(priceSpan);
      els.catalogList.appendChild(btn);
    }
  }

  async function loadSimulatorCatalogPreview() {
    try {
      const res = await fetch("/api/catalog", { headers: apiHeaders(false) });
      if (res.status === 401 || res.status === 403) {
        els.catalogMeta.textContent = "Unlock Studio with Admin Dashboard Token to load catalog.";
        return;
      }
      if (!res.ok) {
        els.catalogMeta.textContent = `Catalog unavailable (HTTP ${res.status}).`;
        return;
      }
      const cat = await res.json();
      updateShopBranding(cat.shop_name);
      renderSimulatorCatalog(cat.items, cat.total_items);
    } catch (_err) {
      els.catalogMeta.textContent = "Failed to load catalog preview.";
    }
  }

  // -------------------------------------------------------------------------
  // Pillar 1: WhatsApp Cloud API Setup
  // -------------------------------------------------------------------------
  function renderSecretStatus(el, configured, masked) {
    if (configured) {
      el.textContent = masked ? `Configured (${masked})` : "Configured";
      el.classList.add("set");
    } else {
      el.textContent = "Not set";
      el.classList.remove("set");
    }
  }

  function renderWhatsAppModeStatus(view) {
    const isLive = view.effective_transport === "meta_cloud";
    els.transportBadge.textContent = isLive ? "Live Cloud API" : "Simulator Mode";
    els.transportBadge.className = isLive ? "badge badge-ok" : "badge badge-neutral";

    els.waLivePill.textContent = isLive ? "Live Cloud API" : "Simulator Mode";
    els.waLivePill.className = isLive ? "badge badge-ok" : "badge badge-neutral";
    els.modeLiveBtn.classList.toggle("active", isLive);
    els.modeSimBtn.classList.toggle("active", !isLive);

    const fields = [
      { key: "phone_id", label: "Phone Number ID" },
      { key: "wa_token", label: "Access Token" },
      { key: "app_secret", label: "App Secret" },
      { key: "verify_token", label: "Verify Token" },
    ];
    const missing = new Set(view.missing_fields || []);
    els.waReadinessList.textContent = "";
    for (const f of fields) {
      const pill = document.createElement("span");
      const ok = !missing.has(f.key);
      pill.className = ok ? "badge badge-ok" : "badge badge-warn";
      pill.textContent = `${ok ? "Ready" : "Missing"}: ${f.label}`;
      els.waReadinessList.appendChild(pill);
    }
  }

  function renderWhatsAppSettings(view) {
    const webhookUrl = `${window.location.origin}${view.webhook_path || "/webhook"}`;
    els.webhookUrlInput.value = webhookUrl;
    renderWhatsAppModeStatus(view);

    if (view.persistence_note) {
      els.waPersistenceNote.textContent = view.persistence_note;
      els.waPersistenceNote.classList.remove("hidden");
    } else {
      els.waPersistenceNote.classList.add("hidden");
    }

    els.waPhoneId.value = view.phone_id || "";
    els.waApiVersion.value = view.meta_api_version || "v22.0";
    els.waCatalogId.value = view.catalog_id || "";
    els.waShopNameInput.value = view.shop_name || "";
    els.waSupportContact.value = view.support_contact || "";
    els.waAdminPhone.value = view.admin_phone || "";
    els.waToken.value = "";
    els.waAppSecret.value = "";
    els.waVerifyToken.value = "";
    state.clearFlags.waToken = false;
    state.clearFlags.appSecret = false;
    state.clearFlags.verifyToken = false;

    renderSecretStatus(els.waTokenStatus, view.wa_token_configured, view.wa_token_masked);
    renderSecretStatus(els.waAppSecretStatus, view.app_secret_configured, view.app_secret_masked);
    renderSecretStatus(
      els.waVerifyTokenStatus,
      view.verify_token_configured,
      view.verify_token_masked
    );

    updateShopBranding(view.shop_name);

    if (view.last_test_status) {
      const ts = view.last_test_at ? ` (${formatTimestamp(view.last_test_at)})` : "";
      els.waLastTestMeta.textContent = `Last connection test: ${view.last_test_status}${ts}`;
    } else {
      els.waLastTestMeta.textContent = "";
    }
  }

  async function loadWhatsAppSettings() {
    const res = await apiJson("/api/settings/whatsapp");
    if (!res.ok) {
      setFeedback(els.waSaveFeedback, res.data.error || "Unable to load WhatsApp settings.", "err");
      return;
    }
    renderWhatsAppSettings(res.data);
  }

  async function switchTransportMode(liveMode) {
    setFeedback(els.waModeFeedback, "Updating transport mode...");
    try {
      const res = await apiJson("/api/settings/whatsapp", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ live_mode: liveMode }),
      });
      if (!res.ok) {
        setFeedback(els.waModeFeedback, res.data.error || "Could not switch mode.", "err");
        return;
      }
      // Update only transport mode & readiness badges so unsaved credential/settings edits
      // and clearFlags in the form below are preserved.
      renderWhatsAppModeStatus(res.data);
      setFeedback(
        els.waModeFeedback,
        liveMode
          ? "Live Meta WhatsApp Cloud API mode activated (ordered pending recovery engaged if needed)."
          : "Switched back to Simulator Mode (dry-run).",
        "ok"
      );
      loadHealth();
    } catch (err) {
      setFeedback(els.waModeFeedback, `Network error: ${err.message}`, "err");
    }
  }

  async function saveWhatsAppSettings(event) {
    event.preventDefault();
    els.saveWaSettingsBtn.disabled = true;
    setFeedback(els.waSaveFeedback, "Saving to SQLite...");
    try {
      const payload = {
        phone_id: els.waPhoneId.value.trim(),
        meta_api_version: els.waApiVersion.value.trim() || "v22.0",
        catalog_id: els.waCatalogId.value.trim(),
        shop_name: els.waShopNameInput.value.trim(),
        support_contact: els.waSupportContact.value.trim(),
        admin_phone: els.waAdminPhone.value.trim(),
        clear_wa_token: state.clearFlags.waToken,
        clear_app_secret: state.clearFlags.appSecret,
        clear_verify_token: state.clearFlags.verifyToken,
      };
      if (els.waToken.value.trim()) payload.wa_token = els.waToken.value.trim();
      if (els.waAppSecret.value.trim()) payload.app_secret = els.waAppSecret.value.trim();
      if (els.waVerifyToken.value.trim()) payload.verify_token = els.waVerifyToken.value.trim();

      const res = await apiJson("/api/settings/whatsapp", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (!res.ok) {
        setFeedback(els.waSaveFeedback, res.data.error || "Failed to save settings.", "err");
        return;
      }
      renderWhatsAppSettings(res.data);
      setFeedback(els.waSaveFeedback, "WhatsApp settings saved cleanly.", "ok");
      loadHealth();
    } catch (err) {
      setFeedback(els.waSaveFeedback, `Network error: ${err.message}`, "err");
    } finally {
      els.saveWaSettingsBtn.disabled = false;
    }
  }

  async function runWhatsAppTestSend(verifyOnly) {
    els.waVerifyOnlyBtn.disabled = true;
    els.waTestSendBtn.disabled = true;
    els.waTestResultBox.classList.remove("hidden");
    els.waTestResultTitle.textContent = verifyOnly
      ? "Verifying Meta Graph API Credentials..."
      : "Verifying & Submitting Test WhatsApp Message...";
    els.waTestResultStatus.textContent = "Calling Meta...";
    els.waTestResultStatus.className = "badge badge-neutral";
    els.waTestResultSummary.textContent = "";
    els.waTestResultJson.textContent = "";

    try {
      const res = await apiJson("/api/whatsapp/test-send", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          to: verifyOnly ? "" : els.waTestRecipient.value.trim(),
          message: els.waTestMessage.value.trim(),
          verify_only: verifyOnly,
        }),
      });

      const d = res.data || {};
      els.waTestResultTitle.textContent = d.message_sent
        ? "Test Message Accepted by Meta API"
        : d.api_accepted
          ? "Meta API Returned Success (No Message ID)"
          : d.verified_connection
            ? "Meta Credentials Verified"
            : "Meta Graph API Check Failed";
      els.waTestResultStatus.textContent = `HTTP ${d.send_http_status || d.verify_http_status || res.status}`;
      els.waTestResultStatus.className = res.ok ? "badge badge-ok" : "badge badge-err";
      const summaryText = d.summary || d.error || "No response summary.";
      els.waTestResultSummary.textContent = summaryText;
      els.waTestResultJson.textContent = JSON.stringify(d, null, 2);
      // Update only the last-test status line so unsaved WhatsApp form edits remain intact.
      els.waLastTestMeta.textContent = `Last connection test: ${summaryText}`;
    } catch (err) {
      els.waTestResultTitle.textContent = "Network Error";
      els.waTestResultStatus.textContent = "Error";
      els.waTestResultStatus.className = "badge badge-err";
      els.waTestResultSummary.textContent = err.message;
    } finally {
      els.waVerifyOnlyBtn.disabled = false;
      els.waTestSendBtn.disabled = false;
    }
  }

  // -------------------------------------------------------------------------
  // Pillar 2: Catalog Manager (Google Sheets Sync, CRUD, Import/Export)
  // -------------------------------------------------------------------------
  function resetProductForm() {
    state.productDraftRevision += 1;
    els.editingOriginalSku.value = "";
    els.productFormTitle.textContent = "Add New Product";
    els.saveProductBtn.textContent = "Add Product";
    els.cancelEditProductBtn.classList.add("hidden");
    els.productEditorForm.reset();
    els.prodCurrency.value = "INR";
    setFeedback(els.productSaveFeedback, "");
  }

  function loadProductIntoForm(item) {
    state.productDraftRevision += 1;
    els.editingOriginalSku.value = item.sku;
    els.productFormTitle.textContent = `Edit Product (${item.sku})`;
    els.saveProductBtn.textContent = "Save Changes";
    els.cancelEditProductBtn.classList.remove("hidden");
    els.prodSku.value = item.sku || "";
    els.prodName.value = item.name || "";
    els.prodCategory.value = item.category || "";
    els.prodPrice.value = item.price != null ? String(item.price) : "";
    els.prodCurrency.value = item.currency || "INR";
    els.prodStock.value = item.stock != null ? String(item.stock) : "";
    els.prodKeywords.value = item.keywords || "";
    els.prodDescription.value = item.description || "";
    els.prodImageUrl.value = item.image_url || "";
    els.prodUpiLink.value = item.upi_link || "";
    setFeedback(els.productSaveFeedback, "");
    els.prodName.focus();
  }

  function csvEscapeCell(val) {
    const s = val == null ? "" : String(val);
    if (/[",\n\r]/.test(s)) {
      return `"${s.replace(/"/g, '""')}"`;
    }
    return s;
  }

  const MAX_SIMULATOR_BODY_BYTES = 262144;

  function formatSandboxPrice(val) {
    if (val == null || !Number.isFinite(val)) return "";
    const s = String(val);
    if (!/[eE]/.test(s)) return s;
    if (Math.abs(val) < 1) {
      return val.toFixed(20).replace(/\.?0+$/, "");
    }
    return s;
  }

  function decodeCsvFormulaNeutralizationClient(cell) {
    const trimmed = String(cell || "").trim();
    if (trimmed.startsWith("'")) {
      const rest = trimmed.slice(1);
      const afterQuotes = rest.replace(/^'+/, "");
      if (afterQuotes.length > 0 && ["=", "+", "-", "@", "\t", "\r"].includes(afterQuotes[0])) {
        return rest;
      }
    }
    return trimmed;
  }

  function serializeSandboxCatalogCsv(items) {
    // Omit `autocatalog_escaped_v1` header so `/api/simulate` reads literal sandbox SKUs unchanged.
    const header = "sku,name,category,description,keywords,price,currency,stock,image_url,upi_link";
    const lines = [header];
    for (const p of items) {
      lines.push(
        [
          p.sku,
          p.name,
          p.category,
          p.description,
          p.keywords,
          formatSandboxPrice(p.price),
          p.currency || "INR",
          p.stock == null ? "" : p.stock,
          p.image_url || "",
          p.upi_link || "",
        ]
          .map(csvEscapeCell)
          .join(",")
      );
    }
    return lines.join("\n");
  }

  function estimateSimulateRequestBytes(csvString) {
    const sampleEnvelope = JSON.stringify({
      session_id: "s".repeat(48),
      message: "m".repeat(100),
      reply_mode: "native_meta",
      custom_csv: csvString,
    });
    return new TextEncoder().encode(sampleEnvelope).length;
  }

  function syncLocalSandboxCatalogToSimulator() {
    els.customCsvInput.value = serializeSandboxCatalogCsv(state.inventory);
    renderInventoryTable();
    renderSimulatorCatalog(state.inventory.slice(0, 50), state.inventory.length);
    els.catalogCountBadge.textContent = `${state.inventory.length} SKUs • Browser Sandbox`;
  }

  function renderInventoryTable() {
    const query = (els.catalogFilterInput.value || "").trim().toLowerCase();
    const filtered = state.inventory.filter((item) => {
      if (!query) return true;
      const hay = `${item.sku} ${item.name} ${item.category} ${item.keywords}`.toLowerCase();
      return hay.includes(query);
    });

    els.catalogTableMeta.textContent =
      query && filtered.length !== state.inventory.length
        ? `Showing ${filtered.length} of ${state.inventory.length} products`
        : `${state.inventory.length} products in active catalog`;

    els.inventoryTableBody.textContent = "";
    if (filtered.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 5;
      td.className = "hint";
      td.textContent = query
        ? "No products match your filter."
        : "Catalog is empty. Add a product or sync a Google Sheet above.";
      tr.appendChild(td);
      els.inventoryTableBody.appendChild(tr);
      return;
    }

    for (const item of filtered) {
      const tr = document.createElement("tr");

      const skuTd = document.createElement("td");
      skuTd.className = "sku-cell";
      skuTd.textContent = item.sku;
      tr.appendChild(skuTd);

      const prodTd = document.createElement("td");
      const title = document.createElement("span");
      title.className = "prod-title";
      title.textContent = item.name;
      prodTd.appendChild(title);
      const subParts = [];
      if (item.category) subParts.push(item.category);
      if (item.upi_link) subParts.push("UPI");
      if (item.image_url) subParts.push("Image");
      if (subParts.length > 0) {
        const meta = document.createElement("span");
        meta.className = "prod-meta";
        meta.textContent = subParts.join(" • ");
        prodTd.appendChild(meta);
      }
      tr.appendChild(prodTd);

      const priceTd = document.createElement("td");
      priceTd.className = "num";
      priceTd.textContent = formatProductPrice(item.price, item.currency);
      tr.appendChild(priceTd);

      const stockTd = document.createElement("td");
      stockTd.className = "num";
      const stockPill = document.createElement("span");
      if (item.stock === 0) {
        stockPill.className = "badge badge-err";
        stockPill.textContent = "Out";
      } else if (item.stock != null) {
        stockPill.className = "badge badge-ok";
        stockPill.textContent = String(item.stock);
      } else {
        stockPill.className = "badge badge-neutral";
        stockPill.textContent = "—";
      }
      stockTd.appendChild(stockPill);
      tr.appendChild(stockTd);

      const actionsTd = document.createElement("td");
      const rowActions = document.createElement("div");
      rowActions.className = "row-actions";

      const editBtn = document.createElement("button");
      editBtn.type = "button";
      editBtn.className = "btn-secondary btn-compact";
      editBtn.textContent = "Edit";
      editBtn.addEventListener("click", () => loadProductIntoForm(item));
      rowActions.appendChild(editBtn);

      const delBtn = document.createElement("button");
      delBtn.type = "button";
      delBtn.className = "btn-danger btn-compact";
      const confirming = state.pendingDeleteSku === item.sku;
      delBtn.textContent = confirming ? "Confirm?" : "Delete";
      delBtn.addEventListener("click", () => {
        if (state.pendingDeleteSku === item.sku) {
          state.pendingDeleteSku = null;
          deleteProduct(item.sku);
        } else {
          state.pendingDeleteSku = item.sku;
          renderInventoryTable();
        }
      });
      rowActions.appendChild(delBtn);

      actionsTd.appendChild(rowActions);
      tr.appendChild(actionsTd);
      els.inventoryTableBody.appendChild(tr);
    }
  }

  async function loadCatalogItems() {
    const res = await apiJson("/api/catalog/items");
    if (!res.ok) {
      els.catalogTableMeta.textContent = res.data.error || "Unable to load catalog manager.";
      return;
    }
    const d = res.data;
    state.inventory = d.items || [];
    state.pendingDeleteSku = null;

    const sourceLabel = formatSourceLabel(d.source);
    els.catalogSourceBadge.textContent = sourceLabel;
    els.catalogSourceBadge.className =
      d.source === "google_sheet" || d.source === "sqlite_managed"
        ? "badge badge-ok"
        : "badge badge-neutral";
    els.catalogCountBadge.textContent = `${d.total_items} SKUs • ${sourceLabel}`;

    if (d.sheet_csv_url && !els.sheetUrlInput.value) {
      els.sheetUrlInput.value = d.sheet_csv_url;
    }
    if (d.last_sheet_sync_at) {
      setFeedback(
        els.sheetSyncFeedback,
        `Last synced ${d.last_sheet_sync_count || d.total_items} items at ${formatTimestamp(d.last_sheet_sync_at)}`,
        "ok"
      );
    }

    renderInventoryTable();
    renderSimulatorCatalog(state.inventory.slice(0, 50), d.total_items);
  }

  async function saveProduct(event) {
    event.preventDefault();
    const originalSku = els.editingOriginalSku.value.trim();
    const isEdit = originalSku.length > 0;
    const submittedRevision = state.productDraftRevision;

    const priceVal = els.prodPrice.value.trim();
    let parsedPrice = null;
    if (priceVal !== "") {
      const p = Number(priceVal);
      if (!Number.isFinite(p) || p < 0) {
        setFeedback(els.productSaveFeedback, "Price must be a non-negative number.", "err");
        return;
      }
      parsedPrice = p;
    }

    const stockVal = els.prodStock.value.trim();
    let parsedStock = null;
    if (stockVal !== "") {
      const n = Number(stockVal);
      if (!Number.isFinite(n) || !Number.isInteger(n) || n < 0) {
        setFeedback(els.productSaveFeedback, "Stock must be a non-negative whole number.", "err");
        return;
      }
      parsedStock = n;
    }

    const payload = {
      sku: els.prodSku.value.trim(),
      name: els.prodName.value.trim(),
      category: els.prodCategory.value.trim(),
      description: els.prodDescription.value.trim(),
      keywords: els.prodKeywords.value.trim(),
      price: parsedPrice,
      currency: els.prodCurrency.value.trim() || "INR",
      stock: parsedStock,
      image_url: els.prodImageUrl.value.trim() || null,
      upi_link: els.prodUpiLink.value.trim() || null,
    };

    if (!state.adminWritable) {
      if (!payload.sku || !payload.name) {
        setFeedback(els.productSaveFeedback, "SKU and Product Name are required.", "err");
        return;
      }
      const lowerSku = payload.sku.toLowerCase();
      const nextInventory = state.inventory.slice();
      if (isEdit) {
        const idx = nextInventory.findIndex(
          (i) => i.sku.toLowerCase() === originalSku.toLowerCase()
        );
        if (idx < 0) {
          setFeedback(els.productSaveFeedback, `SKU ${originalSku} was not found.`, "err");
          return;
        }
        const skuConflict = nextInventory.some(
          (i, iIdx) => iIdx !== idx && i.sku.toLowerCase() === lowerSku
        );
        if (skuConflict) {
          setFeedback(els.productSaveFeedback, `SKU ${payload.sku} already exists.`, "err");
          return;
        }
        nextInventory[idx] = payload;
      } else if (nextInventory.some((i) => i.sku.toLowerCase() === lowerSku)) {
        setFeedback(els.productSaveFeedback, `SKU ${payload.sku} already exists.`, "err");
        return;
      } else {
        nextInventory.push(payload);
      }
      const serialized = serializeSandboxCatalogCsv(nextInventory);
      if (estimateSimulateRequestBytes(serialized) > MAX_SIMULATOR_BODY_BYTES) {
        setFeedback(
          els.productSaveFeedback,
          "Local sandbox catalog exceeds the 256 KB simulator payload limit. Set ADMIN_DASHBOARD_TOKEN to store larger catalogs in SQLite.",
          "err"
        );
        return;
      }
      state.inventory = nextInventory;
      if (state.productDraftRevision === submittedRevision) {
        resetProductForm();
      }
      syncLocalSandboxCatalogToSimulator();
      setFeedback(
        els.productSaveFeedback,
        `Updated ${payload.sku} in local browser sandbox (active in Chat Simulator). Set ADMIN_DASHBOARD_TOKEN to persist in SQLite.`,
        "ok"
      );
      return;
    }

    els.saveProductBtn.disabled = true;
    setFeedback(els.productSaveFeedback, isEdit ? "Saving product..." : "Adding product...");
    try {
      const url = isEdit
        ? `/api/catalog/items/${encodeURIComponent(originalSku)}`
        : "/api/catalog/items";
      const res = await apiJson(url, {
        method: isEdit ? "PUT" : "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (!res.ok) {
        setFeedback(els.productSaveFeedback, res.data.error || "Failed to save product.", "err");
        return;
      }
      if (state.productDraftRevision === submittedRevision) {
        resetProductForm();
      }
      setFeedback(
        els.productSaveFeedback,
        isEdit ? `Updated ${payload.sku}.` : `Added ${payload.sku} to catalog.`,
        "ok"
      );
      await loadCatalogItems();
      loadHealth();
    } catch (err) {
      setFeedback(els.productSaveFeedback, `Network error: ${err.message}`, "err");
    } finally {
      els.saveProductBtn.disabled = false;
    }
  }

  async function deleteProduct(sku) {
    if (!state.adminWritable) {
      state.inventory = state.inventory.filter((i) => i.sku.toLowerCase() !== sku.toLowerCase());
      if (els.editingOriginalSku.value === sku) {
        resetProductForm();
      }
      syncLocalSandboxCatalogToSimulator();
      setFeedback(
        els.productSaveFeedback,
        `Removed ${sku} in local browser sandbox (active in Chat Simulator).`,
        "ok"
      );
      return;
    }

    try {
      const res = await apiJson(`/api/catalog/items/${encodeURIComponent(sku)}`, {
        method: "DELETE",
      });
      if (!res.ok) {
        setFeedback(els.productSaveFeedback, res.data.error || "Failed to delete product.", "err");
        return;
      }
      if (els.editingOriginalSku.value === sku) {
        resetProductForm();
      }
      setFeedback(els.productSaveFeedback, `Deleted ${sku}.`, "ok");
      await loadCatalogItems();
      loadHealth();
    } catch (err) {
      setFeedback(els.productSaveFeedback, `Network error: ${err.message}`, "err");
    }
  }

  async function syncGoogleSheet(useSavedOnly) {
    els.syncSheetBtn.disabled = true;
    els.refreshSheetBtn.disabled = true;
    setFeedback(els.sheetSyncFeedback, "Fetching & validating Google Sheet CSV...");
    try {
      const url = useSavedOnly ? null : els.sheetUrlInput.value.trim() || null;
      const res = await apiJson("/api/catalog/sync-sheet", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sheet_csv_url: url }),
      });
      if (!res.ok) {
        setFeedback(els.sheetSyncFeedback, res.data.error || "Sheet sync failed.", "err");
        return;
      }
      setFeedback(
        els.sheetSyncFeedback,
        `Synced ${res.data.synced_count} products from Google Sheet into SQLite.`,
        "ok"
      );
      await loadCatalogItems();
      loadHealth();
    } catch (err) {
      setFeedback(els.sheetSyncFeedback, `Network error: ${err.message}`, "err");
    } finally {
      els.syncSheetBtn.disabled = false;
      els.refreshSheetBtn.disabled = false;
    }
  }

  function parseCsvRowsClient(csvText) {
    const clean = String(csvText || "").replace(/^\uFEFF/, "");
    const rows = [];
    let row = [];
    let cell = "";
    let inQuotes = false;
    for (let i = 0; i < clean.length; i += 1) {
      const ch = clean[i];
      if (inQuotes) {
        if (ch === '"') {
          if (clean[i + 1] === '"') {
            cell += '"';
            i += 1;
          } else {
            inQuotes = false;
          }
        } else {
          cell += ch;
        }
      } else if (ch === '"') {
        inQuotes = true;
      } else if (ch === ",") {
        row.push(cell);
        cell = "";
      } else if (ch === "\r" || ch === "\n") {
        if (ch === "\r" && clean[i + 1] === "\n") i += 1;
        row.push(cell);
        if (row.some((v) => v.trim() !== "")) rows.push(row);
        row = [];
        cell = "";
      } else {
        cell += ch;
      }
    }
    if (inQuotes) {
      throw new Error("Malformed CSV: unterminated quoted field.");
    }
    row.push(cell);
    if (row.some((v) => v.trim() !== "")) rows.push(row);
    return rows;
  }

  function parseCatalogCsvClient(csvText) {
    const rows = parseCsvRowsClient(csvText);
    if (rows.length < 2) {
      throw new Error("CSV must include a header row and at least one product row.");
    }
    const headers = rows[0].map((h) => h.trim().toLowerCase().replace(/\s+/g, "_"));
    const findCol = (aliases) => headers.findIndex((h) => aliases.includes(h));
    const idxSku = findCol(["sku", "id", "code", "product_code", "retailer_id"]);
    const idxName = findCol(["name", "title", "product_name", "item", "product"]);
    const idxCat = findCol(["category", "type", "collection"]);
    const idxDesc = findCol(["description", "desc", "details"]);
    const idxKw = findCol(["keywords", "tags", "search_terms"]);
    const idxPrice = findCol(["price", "mrp", "cost", "amount", "rate"]);
    const idxCur = findCol(["currency"]);
    const idxStock = findCol(["stock", "qty", "quantity", "inventory", "available"]);
    const idxImg = findCol(["image_url", "image", "photo", "image_link"]);
    const idxUpi = findCol(["upi_link", "upi", "payment_link", "link"]);

    if (idxName < 0) {
      throw new Error("CSV header must contain a `name` (or `title` / `product_name`) column.");
    }

    const decodeEscapes = headers.includes("autocatalog_escaped_v1");
    const get = (r, idx) => (idx >= 0 && idx < r.length ? String(r[idx] || "").trim() : "");
    const getText = (r, idx) => {
      const val = get(r, idx);
      return decodeEscapes ? decodeCsvFormulaNeutralizationClient(val) : val;
    };
    const items = [];
    for (let i = 1; i < rows.length; i += 1) {
      const r = rows[i];
      const name = getText(r, idxName);
      if (!name) continue;
      const rawPrice = get(r, idxPrice);
      let price = null;
      if (rawPrice !== "" && !rawPrice.startsWith("-")) {
        // Align with server parse_price (handles Rs499, Rs. 499, INR499, ₹499, 1,250.50, 499/-).
        const cleaned = rawPrice
          .trim()
          .replace(/^(?:₹|\$|€|£|rs\.?|inr|usd|eur|gbp)\s*/i, "")
          .replace(/\s*(?:\/-|rupees?|rs\.?|inr)\s*$/i, "")
          .replace(/,/g, "")
          .trim();
        if (cleaned !== "" && /^(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$/i.test(cleaned)) {
          const p = Number(cleaned);
          if (Number.isFinite(p) && p >= 0) price = p;
        }
      }
      const rawStock = get(r, idxStock);
      let stock = null;
      if (rawStock !== "") {
        const lowerStock = rawStock.toLowerCase();
        if (
          lowerStock === "out" ||
          lowerStock === "out of stock" ||
          lowerStock === "no" ||
          lowerStock === "false"
        ) {
          stock = 0;
        } else {
          const n = Number(rawStock);
          if (Number.isFinite(n) && Number.isInteger(n) && n >= 0) stock = n;
        }
      }
      items.push({
        sku: getText(r, idxSku),
        name,
        category: getText(r, idxCat),
        description: getText(r, idxDesc),
        keywords: getText(r, idxKw),
        price,
        currency: getText(r, idxCur) || "INR",
        stock,
        image_url: get(r, idxImg) || null,
        upi_link: get(r, idxUpi) || null,
      });
    }
    if (items.length === 0) {
      throw new Error("No valid product rows found in CSV.");
    }
    return items;
  }

  async function runCsvImport() {
    const csv = els.bulkCsvTextarea.value.trim();
    if (!csv) {
      setFeedback(els.csvImportFeedback, "Paste CSV text or upload a .csv file first.", "err");
      return;
    }
    if (!state.adminWritable) {
      try {
        const mode = els.csvImportMode.value === "upsert" ? "upsert" : "replace";
        const parsed = parseCatalogCsvClient(csv);
        const usedSkus = new Set(
          (mode === "upsert" ? state.inventory : [])
            .map((p) => p.sku.toLowerCase())
            .filter(Boolean)
        );
        for (const p of parsed) {
          if (p.sku) usedSkus.add(p.sku.toLowerCase());
        }
        let nextSeq = 1;
        for (const p of parsed) {
          if (!p.sku) {
            let candidate = "";
            do {
              candidate = `SKU-${String(nextSeq).padStart(3, "0")}`;
              nextSeq += 1;
            } while (usedSkus.has(candidate.toLowerCase()));
            p.sku = candidate;
            usedSkus.add(candidate.toLowerCase());
          }
        }
        let nextInventory;
        if (mode === "replace") {
          const deduped = [];
          const seen = new Map();
          for (const p of parsed) {
            const key = p.sku.toLowerCase();
            if (seen.has(key)) {
              deduped[seen.get(key)] = p;
            } else {
              seen.set(key, deduped.length);
              deduped.push(p);
            }
          }
          nextInventory = deduped;
        } else {
          nextInventory = state.inventory.slice();
          for (const p of parsed) {
            const key = p.sku.toLowerCase();
            const existingIdx = nextInventory.findIndex((i) => i.sku.toLowerCase() === key);
            if (existingIdx >= 0) {
              nextInventory[existingIdx] = p;
            } else {
              nextInventory.push(p);
            }
          }
        }
        const serialized = serializeSandboxCatalogCsv(nextInventory);
        const estimatedBytes = estimateSimulateRequestBytes(serialized);
        if (estimatedBytes > MAX_SIMULATOR_BODY_BYTES) {
          setFeedback(
            els.csvImportFeedback,
            `Expanded CSV (${Math.ceil(estimatedBytes / 1024)} KB) exceeds the 256 KB browser simulator limit. Import fewer products or set ADMIN_DASHBOARD_TOKEN to store up to 500 SKUs in SQLite.`,
            "err"
          );
          return;
        }
        state.inventory = nextInventory;
        syncLocalSandboxCatalogToSimulator();
        setFeedback(
          els.csvImportFeedback,
          `Imported ${parsed.length} products into local browser sandbox (${state.inventory.length} total, active in Chat Simulator). Set ADMIN_DASHBOARD_TOKEN to persist in SQLite.`,
          "ok"
        );
      } catch (err) {
        setFeedback(els.csvImportFeedback, err.message || "Invalid CSV format.", "err");
      }
      return;
    }
    els.runCsvImportBtn.disabled = true;
    setFeedback(els.csvImportFeedback, "Importing CSV into SQLite...");
    try {
      const res = await apiJson("/api/catalog/import-csv", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          csv,
          mode: els.csvImportMode.value,
        }),
      });
      if (!res.ok) {
        setFeedback(els.csvImportFeedback, res.data.error || "Import failed.", "err");
        return;
      }
      setFeedback(
        els.csvImportFeedback,
        `Imported ${res.data.imported_count} products (${res.data.total_items} total).`,
        "ok"
      );
      await loadCatalogItems();
      loadHealth();
    } catch (err) {
      setFeedback(els.csvImportFeedback, `Network error: ${err.message}`, "err");
    } finally {
      els.runCsvImportBtn.disabled = false;
    }
  }

  async function downloadCsv(endpoint, filename) {
    setFeedback(els.sheetSyncFeedback, `Preparing ${filename}...`);
    try {
      const response = await fetch(endpoint, { headers: apiHeaders({ Accept: "text/csv" }) });
      if (!response.ok) {
        let msg = `Export failed (HTTP ${response.status})`;
        try {
          const payload = await response.json();
          if (payload.error) msg = payload.error;
        } catch (_e) {
          // keep fallback message
        }
        setFeedback(els.sheetSyncFeedback, msg, "err");
        return;
      }
      const blob = await response.blob();
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = filename;
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      setFeedback(els.sheetSyncFeedback, `Downloaded ${filename}.`, "ok");
    } catch (err) {
      setFeedback(els.sheetSyncFeedback, `Export error: ${err.message}`, "err");
    }
  }

  // -------------------------------------------------------------------------
  // Pillar 3: Gemini 2.5 Flash AI Sales Assistant
  // -------------------------------------------------------------------------
  function renderAiSettings(view) {
    state.aiActive = Boolean(view.active);
    state.aiModel = view.model || "gemini-2.5-flash";

    els.aiEnabledToggle.checked = Boolean(view.enabled);
    els.aiModelSelect.value = state.aiModel;
    const maxRecs = Number(view.max_recommendations);
    const clampedRecs =
      Number.isInteger(maxRecs) && maxRecs >= 1 && maxRecs <= 5 ? String(maxRecs) : "4";
    els.aiMaxRecsSelect.value = clampedRecs;
    els.aiPersonaInput.value = view.persona || "";
    els.aiApiKeyInput.value = "";
    state.clearFlags.aiKey = false;

    if (view.api_key_configured) {
      const src = view.api_key_source === "env" ? "GEMINI_API_KEY env" : "SQLite";
      const mask = view.api_key_masked ? ` ${view.api_key_masked}` : "";
      els.aiKeyStatus.textContent = `Configured (${src}${mask})`;
      els.aiKeyStatus.classList.add("set");
    } else {
      els.aiKeyStatus.textContent = "Not set";
      els.aiKeyStatus.classList.remove("set");
    }

    if (view.active) {
      els.aiConfigPill.textContent = `Active • ${state.aiModel}`;
      els.aiConfigPill.className = "badge badge-ok";
      els.aiStatusBadge.textContent = `AI: ${state.aiModel}`;
      els.aiStatusBadge.className = "badge badge-ok";
    } else if (view.enabled && !view.api_key_configured) {
      els.aiConfigPill.textContent = "Key Required";
      els.aiConfigPill.className = "badge badge-warn";
      els.aiStatusBadge.textContent = "AI Key Needed";
      els.aiStatusBadge.className = "badge badge-warn";
    } else {
      els.aiConfigPill.textContent = "Disabled";
      els.aiConfigPill.className = "badge badge-neutral";
      els.aiStatusBadge.textContent = "AI Off";
      els.aiStatusBadge.className = "badge badge-neutral";
    }

    if (view.last_status) {
      const ts = view.last_tested_at ? ` (${formatTimestamp(view.last_tested_at)})` : "";
      els.aiLastStatusNote.textContent = `${view.last_status}${ts}`;
    } else {
      els.aiLastStatusNote.textContent = "";
    }

    updateStatusLine();
  }

  async function loadAiSettings() {
    const res = await apiJson("/api/settings/ai");
    if (!res.ok) {
      setFeedback(els.aiSaveFeedback, res.data.error || "Unable to load AI settings.", "err");
      return;
    }
    renderAiSettings(res.data);
  }

  async function saveAiSettings(event) {
    event.preventDefault();
    els.saveAiSettingsBtn.disabled = true;
    setFeedback(els.aiSaveFeedback, "Saving AI settings...");
    try {
      const parsedRecs = Number(els.aiMaxRecsSelect.value);
      const maxRecs = Number.isInteger(parsedRecs) && parsedRecs >= 1 && parsedRecs <= 5 ? parsedRecs : 4;
      const payload = {
        enabled: els.aiEnabledToggle.checked,
        model: els.aiModelSelect.value,
        max_recommendations: maxRecs,
        persona: els.aiPersonaInput.value.trim(),
        clear_api_key: state.clearFlags.aiKey,
      };
      if (els.aiApiKeyInput.value.trim()) {
        payload.api_key = els.aiApiKeyInput.value.trim();
      }
      const res = await apiJson("/api/settings/ai", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (!res.ok) {
        setFeedback(els.aiSaveFeedback, res.data.error || "Failed to save AI settings.", "err");
        return;
      }
      renderAiSettings(res.data);
      setFeedback(els.aiSaveFeedback, "AI Assistant settings saved.", "ok");
      loadHealth();
    } catch (err) {
      setFeedback(els.aiSaveFeedback, `Network error: ${err.message}`, "err");
    } finally {
      els.saveAiSettingsBtn.disabled = false;
    }
  }

  async function runAiTest(event) {
    event.preventDefault();
    els.runAiTestBtn.disabled = true;
    els.aiTestResultBox.classList.remove("hidden");
    els.aiTestResultTitle.textContent = "Querying Gemini...";
    els.aiTestResultBadge.textContent = "Running";
    els.aiTestResultBadge.className = "badge badge-neutral";
    els.aiTestReplyPreview.textContent = "";
    els.aiTestSkuChips.textContent = "";
    els.aiTestResultJson.textContent = "";

    try {
      const res = await apiJson("/api/ai/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          query: els.aiTestQuery.value.trim(),
          lang: els.aiTestLang.value,
        }),
      });
      const d = res.data || {};
      if (res.ok && d.ok) {
        els.aiTestResultTitle.textContent = `Verified Catalog SKUs (${d.latency_ms}ms)`;
        els.aiTestResultBadge.textContent = d.prose_guard_rewritten
          ? "SKUs Verified (Prose Guard)"
          : "SKUs Verified";
        els.aiTestResultBadge.className = "badge badge-ok";
        els.aiTestReplyPreview.textContent = d.reply_preview || "";
        const verifiedItems = d.verified_products || [];
        if (verifiedItems.length > 0) {
          for (const prod of verifiedItems) {
            const chip = document.createElement("span");
            chip.className = "badge badge-ok";
            chip.textContent = prod.formatted_price
              ? `${prod.sku} • ${prod.formatted_price}`
              : prod.sku;
            els.aiTestSkuChips.appendChild(chip);
          }
        } else {
          for (const sku of d.recommended_skus || []) {
            const chip = document.createElement("span");
            chip.className = "badge badge-ok";
            chip.textContent = sku;
            els.aiTestSkuChips.appendChild(chip);
          }
        }
        // Update only status text so unsaved AI form edits are never discarded.
        els.aiLastStatusNote.textContent = `Verified ${d.model} (${d.latency_ms}ms, ${(d.recommended_skus || []).length} verified SKU(s))`;
      } else {
        els.aiTestResultTitle.textContent = "AI Test Failed";
        els.aiTestResultBadge.textContent = `HTTP ${res.status}`;
        els.aiTestResultBadge.className = "badge badge-err";
        const errMsg = d.error || "Gemini API call failed.";
        els.aiTestReplyPreview.textContent = errMsg;
        els.aiLastStatusNote.textContent = `Test failed: ${errMsg}`;
      }
      els.aiTestResultJson.textContent = JSON.stringify(d, null, 2);
    } catch (err) {
      els.aiTestResultTitle.textContent = "Network Error";
      els.aiTestResultBadge.textContent = "Error";
      els.aiTestResultBadge.className = "badge badge-err";
      els.aiTestReplyPreview.textContent = err.message;
      els.aiLastStatusNote.textContent = `Test failed: ${err.message}`;
    } finally {
      els.runAiTestBtn.disabled = false;
    }
  }

  // -------------------------------------------------------------------------
  // Health & Boot
  // -------------------------------------------------------------------------
  async function loadHealth() {
    try {
      const res = await fetch("/health");
      if (res.ok) {
        const health = await res.json();
        els.healthBadge.textContent = `Healthy • ${health.mode}`;
        els.healthBadge.className = "badge badge-ok";
        els.catalogCountBadge.textContent = `${health.catalog.items} SKUs • ${formatSourceLabel(health.catalog.source)}`;
      } else {
        els.healthBadge.textContent = `Degraded (HTTP ${res.status})`;
        els.healthBadge.className = "badge badge-err";
      }
    } catch (_err) {
      els.healthBadge.textContent = "Server unreachable";
      els.healthBadge.className = "badge badge-err";
    }
  }

  async function loadAllStudioPanels() {
    await Promise.all([
      loadHealth(),
      loadSimulatorCatalogPreview(),
      loadWhatsAppSettings(),
      loadCatalogItems(),
      loadAiSettings(),
    ]);
  }

  async function boot() {
    els.webhookUrlInput.value = `${window.location.origin}/webhook`;
    const statusRes = await apiJson("/api/studio/status");
    const statusData = statusRes.ok ? statusRes.data : {};
    state.adminWritable = Boolean(statusData.admin_writable);
    state.liveModeAllowed = Boolean(statusData.live_mode_allowed);

    if (statusRes.ok && statusData.auth_required && !statusData.unlocked) {
      els.adminAuthBar.classList.remove("hidden");
      els.demoReadOnlyBar.classList.add("hidden");
      if (statusData.run_mode === "production") {
        els.catalogMeta.textContent = "Unlock Studio with Admin Dashboard Token to load catalog.";
        await loadHealth();
      } else {
        await Promise.all([loadHealth(), loadSimulatorCatalogPreview()]);
      }
    } else {
      els.adminAuthBar.classList.add("hidden");
      els.demoReadOnlyBar.classList.toggle("hidden", state.adminWritable);
      await loadAllStudioPanels();
    }
    updateStatusLine();
    appendSystemNote(
      "AutoCatalog Studio ready. Test multilingual queries here, or explore WhatsApp Cloud API Setup, Catalog Manager, and Gemini AI in the tabs above."
    );
  }

  // -------------------------------------------------------------------------
  // Event Bindings
  // -------------------------------------------------------------------------
  els.adminAuthForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    state.adminToken = els.adminTokenInput.value.trim();
    try {
      const res = await apiJson("/api/studio/status");
      if (res.ok && res.data.unlocked) {
        state.adminWritable = Boolean(res.data.admin_writable);
        state.liveModeAllowed = Boolean(res.data.live_mode_allowed);
        els.adminAuthBar.classList.add("hidden");
        els.demoReadOnlyBar.classList.toggle("hidden", state.adminWritable);
        els.adminTokenInput.value = "";
        setFeedback(document.getElementById("adminAuthFeedback"), "");
        await loadAllStudioPanels();
      } else {
        setFeedback(
          document.getElementById("adminAuthFeedback"),
          "Invalid admin dashboard token.",
          "err"
        );
      }
    } catch (err) {
      setFeedback(
        document.getElementById("adminAuthFeedback"),
        `Network error: ${err.message}`,
        "err"
      );
    }
  });

  // Simulator events
  els.chatForm.addEventListener("submit", (event) => {
    event.preventDefault();
    const msg = els.messageInput.value;
    els.messageInput.value = "";
    sendMessage(msg);
  });

  document.querySelectorAll("[data-lang-cmd]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const cmd = btn.getAttribute("data-lang-cmd");
      if (cmd) sendMessage(cmd);
    });
  });

  document.querySelectorAll("[data-mode]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.replyMode = btn.getAttribute("data-mode") || "text_card";
      document.querySelectorAll("[data-mode]").forEach((b) => {
        b.classList.toggle("active", b === btn);
      });
      updateStatusLine();
    });
  });

  document.querySelectorAll("[data-query]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const q = btn.getAttribute("data-query");
      if (q) sendMessage(q);
    });
  });

  document.querySelectorAll("[data-tab]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.getAttribute("data-tab");
      document.querySelectorAll("[data-tab]").forEach((b) => {
        const active = b === btn;
        b.classList.toggle("active", active);
        b.setAttribute("aria-selected", String(active));
      });
      document.getElementById("tabBrowse").classList.toggle("active", target === "browse");
      document.getElementById("tabCsv").classList.toggle("active", target === "csv");
    });
  });

  els.clearCsvBtn.addEventListener("click", () => {
    els.customCsvInput.value = "";
    appendSystemNote("Switched back to server catalog.");
  });

  els.resetChatBtn.addEventListener("click", () => {
    state.sessionId = `web-${Math.random().toString(36).slice(2, 10)}`;
    state.lang = "en";
    els.sendBtn.disabled = false;
    els.chatThread.textContent = "";
    updateStatusLine();
    appendSystemNote("Started a fresh customer session (EN).");
  });

  // WhatsApp Setup events
  els.modeSimBtn.addEventListener("click", () => switchTransportMode(false));
  els.modeLiveBtn.addEventListener("click", () => switchTransportMode(true));

  els.copyWebhookBtn.addEventListener("click", async () => {
    const val = els.webhookUrlInput.value;
    try {
      await navigator.clipboard.writeText(val);
      els.copyWebhookBtn.textContent = "Copied";
      setTimeout(() => {
        els.copyWebhookBtn.textContent = "Copy URL";
      }, 1600);
    } catch (_err) {
      els.webhookUrlInput.select();
      document.execCommand("copy");
    }
  });

  els.clearWaTokenBtn.addEventListener("click", () => {
    state.clearFlags.waToken = true;
    els.waToken.value = "";
    els.waTokenStatus.textContent = "Will clear on Save";
    els.waTokenStatus.classList.remove("set");
  });
  els.waToken.addEventListener("input", () => {
    if (els.waToken.value.trim()) state.clearFlags.waToken = false;
  });
  els.clearAppSecretBtn.addEventListener("click", () => {
    state.clearFlags.appSecret = true;
    els.waAppSecret.value = "";
    els.waAppSecretStatus.textContent = "Will clear on Save";
    els.waAppSecretStatus.classList.remove("set");
  });
  els.waAppSecret.addEventListener("input", () => {
    if (els.waAppSecret.value.trim()) state.clearFlags.appSecret = false;
  });
  els.clearVerifyTokenBtn.addEventListener("click", () => {
    state.clearFlags.verifyToken = true;
    els.waVerifyToken.value = "";
    els.waVerifyTokenStatus.textContent = "Will clear on Save";
    els.waVerifyTokenStatus.classList.remove("set");
  });
  els.waVerifyToken.addEventListener("input", () => {
    if (els.waVerifyToken.value.trim()) state.clearFlags.verifyToken = false;
  });

  els.waSettingsForm.addEventListener("submit", saveWhatsAppSettings);
  els.waVerifyOnlyBtn.addEventListener("click", () => runWhatsAppTestSend(true));
  els.waTestSendForm.addEventListener("submit", (event) => {
    event.preventDefault();
    runWhatsAppTestSend(false);
  });

  // Catalog Manager events
  els.sheetSyncForm.addEventListener("submit", (event) => {
    event.preventDefault();
    syncGoogleSheet(false);
  });
  els.refreshSheetBtn.addEventListener("click", () => syncGoogleSheet(true));
  els.toggleCsvImportBtn.addEventListener("click", () => {
    els.csvImportDrawer.classList.toggle("hidden");
  });
  els.cancelCsvImportBtn.addEventListener("click", () => {
    els.csvImportDrawer.classList.add("hidden");
  });
  els.csvFileInput.addEventListener("change", () => {
    const file = els.csvFileInput.files && els.csvFileInput.files[0];
    if (!file) return;
    const reader = new FileReader();
    reader.onload = () => {
      els.bulkCsvTextarea.value = String(reader.result || "");
      setFeedback(els.csvImportFeedback, `Loaded ${file.name}. Click Import Products to apply.`);
    };
    reader.readAsText(file);
  });
  els.runCsvImportBtn.addEventListener("click", runCsvImport);
  els.exportMetaCsvBtn.addEventListener("click", () =>
    downloadCsv("/api/catalog/export-meta-csv", "meta-commerce-catalog.csv")
  );
  els.exportSheetCsvBtn.addEventListener("click", () =>
    downloadCsv("/api/catalog/export-sheet-csv", "autocatalog-sheet.csv")
  );
  els.catalogFilterInput.addEventListener("input", renderInventoryTable);
  els.productEditorForm.addEventListener("input", () => {
    state.productDraftRevision += 1;
  });
  els.productEditorForm.addEventListener("submit", saveProduct);
  els.cancelEditProductBtn.addEventListener("click", resetProductForm);

  // AI Assistant events
  els.clearAiKeyBtn.addEventListener("click", () => {
    state.clearFlags.aiKey = true;
    els.aiApiKeyInput.value = "";
    els.aiKeyStatus.textContent = "Will clear on Save";
    els.aiKeyStatus.classList.remove("set");
  });
  els.aiApiKeyInput.addEventListener("input", () => {
    if (els.aiApiKeyInput.value.trim()) state.clearFlags.aiKey = false;
  });
  document.querySelectorAll("[data-persona-preset]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const preset = btn.getAttribute("data-persona-preset");
      if (preset) els.aiPersonaInput.value = preset;
    });
  });
  document.querySelectorAll("[data-ai-probe]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const probe = btn.getAttribute("data-ai-probe");
      if (probe) els.aiTestQuery.value = probe;
    });
  });
  els.aiSettingsForm.addEventListener("submit", saveAiSettings);
  els.aiTestForm.addEventListener("submit", runAiTest);

  boot();
})();
