(() => {
  "use strict";

  const state = {
    sessionId: `web-${Math.random().toString(36).slice(2, 10)}`,
    replyMode: "text_card",
    lang: "en",
  };

  const els = {
    shopTitle: document.getElementById("shopTitle"),
    waShopName: document.getElementById("waShopName"),
    waStatusLine: document.getElementById("waStatusLine"),
    healthBadge: document.getElementById("healthBadge"),
    catalogMeta: document.getElementById("catalogMeta"),
    catalogList: document.getElementById("catalogList"),
    customCsvInput: document.getElementById("customCsvInput"),
    clearCsvBtn: document.getElementById("clearCsvBtn"),
    chatThread: document.getElementById("chatThread"),
    chatForm: document.getElementById("chatForm"),
    messageInput: document.getElementById("messageInput"),
    sendBtn: document.getElementById("sendBtn"),
    resetChatBtn: document.getElementById("resetChatBtn"),
  };

  function formatProductPrice(price, currency) {
    if (price == null || !Number.isFinite(Number(price))) {
      return "Catalog";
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
    const formatted = Math.abs(num - Math.round(num)) < 1e-6 ? String(Math.round(num)) : num.toFixed(2);
    return `${symbol}${formatted}`;
  }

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
    // Safely render *bold* spans using DOM text nodes only (never innerHTML).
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

  function appendBotReply(item) {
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

  function updateStatusLine() {
    const modeLabel =
      state.replyMode === "native_meta" ? "Native Meta Catalog" : "Zero-Setup Cards";
    els.waStatusLine.textContent = `WhatsApp Cloud API v22.0 • ${modeLabel} • ${state.lang.toUpperCase()}`;

    document.querySelectorAll("[data-lang]").forEach((btn) => {
      btn.classList.toggle("active", btn.getAttribute("data-lang") === state.lang);
    });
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
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          session_id: requestSessionId,
          message: trimmed,
          reply_mode: state.replyMode,
          custom_csv: customCsv || null,
        }),
      });

      const data = await response.json();
      if (state.sessionId !== requestSessionId) {
        return;
      }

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

      for (const item of data.replies || []) {
        appendBotReply(item);
      }
    } catch (err) {
      if (state.sessionId !== requestSessionId) {
        return;
      }
      appendSystemNote(`Network error: ${err.message}`);
    } finally {
      if (state.sessionId === requestSessionId) {
        els.sendBtn.disabled = false;
        els.messageInput.focus();
      }
    }
  }

  function renderCatalogError(message) {
    els.catalogMeta.textContent = message;
    els.catalogList.textContent = "";
    const retryBtn = document.createElement("button");
    retryBtn.type = "button";
    retryBtn.className = "btn-secondary";
    retryBtn.textContent = "Retry loading catalog";
    retryBtn.addEventListener("click", () => {
      els.catalogMeta.textContent = "Loading catalog...";
      els.catalogList.textContent = "";
      loadCatalog();
    });
    els.catalogList.appendChild(retryBtn);
  }

  async function loadCatalog() {
    try {
      const catalogRes = await fetch("/api/catalog");
      if (!catalogRes.ok) {
        let errText = `Catalog unavailable (HTTP ${catalogRes.status}).`;
        try {
          const payload = await catalogRes.json();
          if (payload && payload.error) {
            errText = payload.error;
          }
        } catch (_parseErr) {
          // Keep status-based fallback message.
        }
        renderCatalogError(errText);
        return;
      }

      const cat = await catalogRes.json();
      els.shopTitle.textContent = cat.shop_name || "AutoCatalog WhatsApp";
      els.waShopName.textContent = cat.shop_name || "AutoCatalog Store";
      els.catalogMeta.textContent = `${cat.total_items} products loaded. Click any item to query its SKU.`;
      els.catalogList.textContent = "";

      for (const item of cat.items || []) {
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
        subSpan.textContent = `${item.sku} • ${item.category}`;
        left.appendChild(nameSpan);
        left.appendChild(subSpan);

        const priceSpan = document.createElement("span");
        priceSpan.className = "catalog-item-price";
        priceSpan.textContent = formatProductPrice(item.price, item.currency);

        btn.appendChild(left);
        btn.appendChild(priceSpan);
        els.catalogList.appendChild(btn);
      }
    } catch (_err) {
      renderCatalogError("Failed to load catalog due to a network error.");
    }
  }

  async function loadInitialState() {
    try {
      const healthRes = await fetch("/health");
      if (healthRes.ok) {
        const health = await healthRes.json();
        els.healthBadge.textContent = `Healthy • ${health.mode} • ${health.catalog.items} SKUs`;
        els.healthBadge.className = "badge badge-ok";
      } else {
        els.healthBadge.textContent = `Degraded (HTTP ${healthRes.status})`;
      }
    } catch (_err) {
      els.healthBadge.textContent = "Server unreachable";
    }

    await loadCatalog();
    updateStatusLine();
    appendSystemNote("Interactive simulator ready. No Meta credentials needed. Try a quick query or type below.");
  }

  // Event bindings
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

  loadInitialState();
})();
