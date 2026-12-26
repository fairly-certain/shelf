(() => {
  "use strict";

  const STORAGE_KEY = "shelf_inbox_token_v1";
  const MAX_UPLOAD_BYTES = 16 * 1024 * 1024;
  const ALLOWED_IMAGE_MIMES = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

  let token = "";
  let deviceScope = "read-write";
  let nowItem = null;
  let activeKind = "";
  let nextCursor = null;
  let searchTimer = null;
  let searchGen = 0;
  let nowGen = 0;
  let nowThumbUrl = null;
  const listThumbUrls = new Set();

  const $ = (id) => document.getElementById(id);
  const authView = $("auth-view");
  const mainView = $("main-view");
  const authForm = $("auth-form");
  const tokenInput = $("token-input");
  const connectBtn = $("connect-btn");
  const authError = $("auth-error");
  const deviceMeta = $("device-meta");
  const refreshBtn = $("refresh-btn");
  const disconnectBtn = $("disconnect-btn");

  const nowSection = $("now-section");
  const nowMeta = $("now-meta");
  const nowBody = $("now-body");
  const nowThumb = $("now-thumb");
  const nowCopyBtn = $("now-copy-btn");
  const nowOpenLink = $("now-open-link");
  const nowDownloadBtn = $("now-download-btn");

  const sendSection = $("send-section");
  const sendText = $("send-text");
  const pasteSendBtn = $("paste-send-btn");
  const sendBtn = $("send-btn");
  const photoInput = $("photo-input");
  const sendStatus = $("send-status");

  const historySection = $("history-section");
  const searchInput = $("search-input");
  const kindBar = $("kind-bar");
  const listStatus = $("list-status");
  const clipList = $("clip-list");
  const loadMoreBtn = $("load-more-btn");

  function revokeNowThumb() {
    if (nowThumbUrl) {
      URL.revokeObjectURL(nowThumbUrl);
      nowThumbUrl = null;
    }
  }

  function clearListThumbUrls() {
    for (const url of listThumbUrls) {
      URL.revokeObjectURL(url);
    }
    listThumbUrls.clear();
  }

  function safeHttpUrl(raw) {
    if (!raw) return null;
    try {
      const parsed = new URL(raw);
      if (parsed.protocol === "http:" || parsed.protocol === "https:") {
        return parsed.toString();
      }
    } catch (_) {
      return null;
    }
    return null;
  }

  function sanitizeAsciiHeader(raw, fallback) {
    const cleaned = String(raw || "")
      .replace(/[\u0000-\u001F\u007F-\uFFFF]/g, " ")
      .replace(/\s+/g, " ")
      .trim()
      .slice(0, 120);
    return cleaned || fallback;
  }

  function formatAge(ms) {
    if (!ms) return "";
    const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000));
    if (diffSec < 60) return "just now";
    const min = Math.floor(diffSec / 60);
    if (min < 60) return `${min}m ago`;
    const hr = Math.floor(min / 60);
    if (hr < 24) return `${hr}h ago`;
    const days = Math.floor(hr / 24);
    return `${days}d ago`;
  }

  function formatBytes(n) {
    if (!n || n < 1024) return `${n || 0} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  }

  function randomKey() {
    if (window.crypto && crypto.randomUUID) {
      return crypto.randomUUID();
    }
    return `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  }

  async function apiFetch(path, options = {}) {
    const headers = new Headers(options.headers || {});
    headers.set("Authorization", `Bearer ${token}`);
    const res = await fetch(path, { ...options, headers, cache: "no-store" });
    if (res.status === 401) {
      disconnect("Token rejected or revoked. Paste a valid device token.");
      throw new Error("Unauthorized");
    }
    return res;
  }

  async function copyString(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch (_) {
        // Fall back to execCommand below on older or restricted contexts.
      }
    }
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.focus();
    ta.select();
    try {
      ta.setSelectionRange(0, text.length);
    } catch (_) {
      // Ignore range errors on unsupported inputs.
    }
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch (_) {
      ok = false;
    }
    document.body.removeChild(ta);
    return ok;
  }

  // Preserves Safari/mobile user activation by initiating ClipboardItem write before awaiting fetch.
  async function copyItemText(item) {
    if (typeof item.text === "string" && !item.truncated) {
      return copyString(item.text);
    }
    if (
      typeof ClipboardItem !== "undefined" &&
      navigator.clipboard &&
      typeof navigator.clipboard.write === "function"
    ) {
      try {
        const blobPromise = fetchFullText(item).then((full) => {
          if (full === null) throw new Error("Unavailable");
          return new Blob([full], { type: "text/plain" });
        });
        await navigator.clipboard.write([new ClipboardItem({ "text/plain": blobPromise })]);
        return true;
      } catch (err) {
        if (err && err.message === "Unavailable") return null;
        // Fall through to standard async fetch + copyString for browsers without Promise ClipboardItem.
      }
    }
    const full = await fetchFullText(item);
    if (full === null) return null;
    return copyString(full);
  }

  async function loadNowThumb(itemId, gen) {
    try {
      const res = await apiFetch(`/item/${encodeURIComponent(itemId)}/thumb`);
      if (!res.ok) return;
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      if (gen !== nowGen || !token) {
        URL.revokeObjectURL(url);
        return;
      }
      revokeNowThumb();
      nowThumbUrl = url;
      nowThumb.src = url;
      nowThumb.hidden = false;
    } catch (_) {
      // Ignore transient thumbnail errors.
    }
  }

  async function loadListThumb(itemId, imgEl, gen) {
    try {
      const res = await apiFetch(`/item/${encodeURIComponent(itemId)}/thumb`);
      if (!res.ok) return;
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      if (gen !== searchGen || !token) {
        URL.revokeObjectURL(url);
        return;
      }
      listThumbUrls.add(url);
      imgEl.src = url;
      imgEl.hidden = false;
    } catch (_) {
      // Ignore transient thumbnail errors.
    }
  }

  async function downloadRaw(item) {
    try {
      const res = await apiFetch(`/item/${encodeURIComponent(item.id)}/raw`);
      if (!res.ok) {
        showStatus(sendStatus, `Download failed (HTTP ${res.status})`, true);
        return;
      }
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      const ext =
        item.mime === "image/png" ? "png" :
        item.mime === "image/jpeg" ? "jpg" :
        item.mime === "image/webp" ? "webp" :
        item.mime === "image/gif" ? "gif" : "bin";
      a.download = `shelf-${item.short_id}.${ext}`;
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      setTimeout(() => URL.revokeObjectURL(url), 5000);
    } catch (err) {
      if (err && err.message !== "Unauthorized") {
        showStatus(sendStatus, "Could not download file.", true);
      }
    }
  }

  function showStatus(el, text, isError) {
    el.textContent = text;
    el.classList.toggle("error", Boolean(isError));
    el.hidden = !text;
  }

  function describeMeta(item) {
    const parts = [];
    if (item.source_app) parts.push(item.source_app);
    else if (item.kind) parts.push(item.kind);
    if (item.site) parts.push(item.site);
    const age = formatAge(item.updated_at_ms);
    if (age) parts.push(age);
    if (item.kind === "image" && item.byte_size) parts.push(formatBytes(item.byte_size));
    return parts.join(" · ");
  }

  function renderNow(data, gen) {
    nowItem = data.item || null;
    if (data.device) {
      deviceMeta.textContent = data.device;
      deviceMeta.hidden = false;
    }
    if (data.scope) {
      deviceScope = data.scope;
      sendSection.hidden = deviceScope === "read-only";
      nowSection.hidden = deviceScope === "write-only";
      historySection.hidden = deviceScope === "write-only";
    }

    revokeNowThumb();
    nowThumb.hidden = true;
    nowThumb.removeAttribute("src");
    nowOpenLink.hidden = true;
    nowOpenLink.removeAttribute("href");
    nowDownloadBtn.hidden = true;

    if (!nowItem) {
      nowMeta.textContent = "";
      nowBody.textContent = "No clips yet.";
      nowBody.classList.remove("code");
      nowCopyBtn.disabled = true;
      return;
    }

    nowMeta.textContent = describeMeta(nowItem);
    nowBody.classList.toggle("code", nowItem.kind === "code");
    const displayText = nowItem.text !== null && nowItem.text !== undefined
      ? nowItem.text
      : (nowItem.preview_text || `${nowItem.kind} clip`);
    nowBody.textContent = displayText;

    const canCopyText = typeof nowItem.text === "string" && nowItem.presence === "here";
    nowCopyBtn.disabled = !canCopyText;
    nowCopyBtn.textContent = "Copy";

    const link = safeHttpUrl(nowItem.kind === "link" ? (nowItem.text || nowItem.source_url) : nowItem.source_url);
    if (link) {
      nowOpenLink.href = link;
      nowOpenLink.hidden = false;
    }

    if (nowItem.has_thumbnail) {
      loadNowThumb(nowItem.id, gen);
    }
    if (nowItem.kind === "image" && nowItem.presence === "here") {
      nowDownloadBtn.hidden = false;
    }
  }

  async function loadNow() {
    const gen = ++nowGen;
    const res = await apiFetch("/now");
    if (gen !== nowGen) return;
    if (res.status === 403) {
      const err = await res.json().catch(() => ({}));
      deviceScope = err.scope || "write-only";
      deviceMeta.textContent = err.device || "Write-only device";
      deviceMeta.hidden = false;
      nowSection.hidden = true;
      historySection.hidden = true;
      sendSection.hidden = false;
      return;
    }
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const data = await res.json();
    if (gen !== nowGen) return;
    renderNow(data, gen);
  }

  async function fetchFullText(item) {
    if (typeof item.text === "string" && !item.truncated) {
      return item.text;
    }
    const res = await apiFetch(`/item/${encodeURIComponent(item.id)}`);
    if (!res.ok) return null;
    const data = await res.json();
    return typeof data.text === "string" ? data.text : null;
  }

  function buildClipRow(item, gen) {
    const li = document.createElement("li");
    li.className = "clip-row";

    const content = document.createElement("div");
    content.className = item.kind === "code" ? "clip-content code" : "clip-content";
    content.textContent = item.preview_text || `${item.kind} clip`;
    li.appendChild(content);

    if (item.has_thumbnail) {
      const img = document.createElement("img");
      img.className = "thumb";
      img.alt = "Image thumbnail";
      img.hidden = true;
      li.appendChild(img);
      loadListThumb(item.id, img, gen);
    }

    let expanded = false;
    content.addEventListener("click", async () => {
      if (expanded || item.kind === "image" || item.presence !== "here") return;
      expanded = true;
      try {
        const full = await fetchFullText(item);
        if (full) content.textContent = full;
      } catch (_) {
        expanded = false;
      }
    });

    const foot = document.createElement("div");
    foot.className = "clip-foot";

    const meta = document.createElement("span");
    meta.className = "meta";
    meta.textContent = describeMeta(item);
    foot.appendChild(meta);

    const actions = document.createElement("div");
    actions.className = "clip-actions";

    if (item.kind === "image" && item.presence === "here") {
      const dl = document.createElement("button");
      dl.type = "button";
      dl.className = "btn secondary small";
      dl.textContent = "Download";
      dl.addEventListener("click", () => downloadRaw(item));
      actions.appendChild(dl);
    } else if (item.kind !== "file" && item.presence === "here") {
      const copyBtn = document.createElement("button");
      copyBtn.type = "button";
      copyBtn.className = "btn secondary small";
      copyBtn.textContent = "Copy";
      copyBtn.addEventListener("click", async () => {
        copyBtn.disabled = true;
        try {
          const outcome = await copyItemText(item);
          copyBtn.textContent = outcome === null ? "Unavailable" : (outcome ? "Copied" : "Failed");
        } catch (_) {
          copyBtn.textContent = "Failed";
        } finally {
          setTimeout(() => {
            copyBtn.textContent = "Copy";
            copyBtn.disabled = false;
          }, 1400);
        }
      });
      actions.appendChild(copyBtn);
    }

    foot.appendChild(actions);
    li.appendChild(foot);
    return li;
  }

  async function runSearch(append) {
    if (deviceScope === "write-only") return;
    const gen = ++searchGen;
    const params = new URLSearchParams();
    const q = searchInput.value.trim();
    if (q) params.set("q", q);
    if (activeKind) params.set("kind", activeKind);
    params.set("limit", "25");
    if (append && nextCursor) params.set("cursor", nextCursor);

    const res = await apiFetch(`/search?${params.toString()}`);
    if (gen !== searchGen) return;
    if (!res.ok) {
      listStatus.textContent = `Search failed (HTTP ${res.status})`;
      listStatus.hidden = false;
      return;
    }
    const data = await res.json();
    if (gen !== searchGen) return;

    if (!append) {
      clearListThumbUrls();
      clipList.textContent = "";
    }
    for (const item of data.items || []) {
      clipList.appendChild(buildClipRow(item, gen));
    }
    nextCursor = data.next_cursor || null;
    loadMoreBtn.hidden = !data.has_more;

    if (!append && (!data.items || data.items.length === 0)) {
      listStatus.textContent = q ? "No matching clips." : "No clips yet.";
      listStatus.hidden = false;
    } else {
      listStatus.hidden = true;
    }
  }

  async function sendPlainText(text, clearComposer) {
    if (!text) {
      showStatus(sendStatus, "Nothing to send.", true);
      return;
    }
    showStatus(sendStatus, "Sending…", false);
    try {
      const res = await apiFetch("/clip", {
        method: "POST",
        headers: {
          "Content-Type": "text/plain; charset=utf-8",
          "X-Shelf-Idempotency-Key": randomKey(),
        },
        body: text,
      });
      if (!res.ok) {
        const err = await res.json().catch(() => ({}));
        showStatus(sendStatus, err.message || `Failed (HTTP ${res.status})`, true);
        return;
      }
      const data = await res.json();
      if (clearComposer) sendText.value = "";
      showStatus(sendStatus, `Sent · ${data.item.short_id}`, false);
      if (deviceScope !== "write-only") {
        await Promise.all([loadNow(), runSearch(false)]);
      }
    } catch (err) {
      if (err && err.message !== "Unauthorized") {
        showStatus(sendStatus, "Could not send clip.", true);
      }
    }
  }

  async function sendImageFile(file) {
    if (!file) return;
    if (file.size > MAX_UPLOAD_BYTES) {
      showStatus(sendStatus, "Photo is larger than the 16 MB limit.", true);
      photoInput.value = "";
      return;
    }
    const declared = (file.type || "").toLowerCase();
    if (declared && !ALLOWED_IMAGE_MIMES.has(declared)) {
      showStatus(
        sendStatus,
        `Unsupported image format (${declared}). Use PNG, JPEG, WebP, or GIF.`,
        true,
      );
      photoInput.value = "";
      return;
    }
    const mime = declared || "image/jpeg";
    const safeTitle = sanitizeAsciiHeader(file.name, "Phone photo");
    showStatus(sendStatus, `Uploading ${safeTitle}…`, false);
    try {
      const res = await apiFetch("/clip", {
        method: "POST",
        headers: {
          "Content-Type": mime,
          "X-Shelf-Title": safeTitle,
          "X-Shelf-Idempotency-Key": randomKey(),
        },
        body: file,
      });
      if (!res.ok) {
        const err = await res.json().catch(() => ({}));
        showStatus(sendStatus, err.message || `Upload failed (HTTP ${res.status})`, true);
        return;
      }
      const data = await res.json();
      showStatus(sendStatus, `Sent photo · ${data.item.short_id}`, false);
      if (deviceScope !== "write-only") {
        await Promise.all([loadNow(), runSearch(false)]);
      }
    } catch (err) {
      if (err && err.message !== "Unauthorized") {
        showStatus(sendStatus, "Could not upload photo.", true);
      }
    } finally {
      photoInput.value = "";
    }
  }

  function disconnect(message) {
    token = "";
    nowItem = null;
    nextCursor = null;
    nowGen += 1;
    searchGen += 1;
    revokeNowThumb();
    clearListThumbUrls();
    try {
      localStorage.removeItem(STORAGE_KEY);
    } catch (_) {
      // Ignore storage errors.
    }
    authView.hidden = false;
    mainView.hidden = true;
    refreshBtn.hidden = true;
    disconnectBtn.hidden = true;
    deviceMeta.hidden = true;
    if (message) showStatus(authError, message, true);
  }

  async function connectWith(candidate) {
    const cleaned = candidate.trim();
    if (!cleaned) {
      showStatus(authError, "Paste a device token first.", true);
      return;
    }
    token = cleaned;
    connectBtn.disabled = true;
    showStatus(authError, "", false);
    try {
      await loadNow();
      try {
        localStorage.setItem(STORAGE_KEY, token);
      } catch (_) {
        // Ignore private browsing storage refusal.
      }
      tokenInput.value = "";
      authView.hidden = true;
      mainView.hidden = false;
      refreshBtn.hidden = false;
      disconnectBtn.hidden = false;
      if (deviceScope !== "write-only") {
        await runSearch(false);
      }
    } catch (err) {
      token = "";
      if (err && err.message !== "Unauthorized") {
        showStatus(authError, `Could not reach Shelf (${err.message}).`, true);
      }
    } finally {
      connectBtn.disabled = false;
    }
  }

  authForm.addEventListener("submit", (ev) => {
    ev.preventDefault();
    connectWith(tokenInput.value);
  });

  disconnectBtn.addEventListener("click", () => disconnect(""));

  refreshBtn.addEventListener("click", () => {
    if (!token) return;
    loadNow().catch(() => {});
    if (deviceScope !== "write-only") {
      runSearch(false).catch(() => {});
    }
  });

  nowCopyBtn.addEventListener("click", async () => {
    if (!nowItem) return;
    const current = nowItem;
    nowCopyBtn.disabled = true;
    try {
      const outcome = await copyItemText(current);
      nowCopyBtn.textContent = outcome === null ? "Unavailable" : (outcome ? "Copied" : "Copy failed");
    } catch (_) {
      nowCopyBtn.textContent = "Copy failed";
    } finally {
      setTimeout(() => {
        nowCopyBtn.textContent = "Copy";
        nowCopyBtn.disabled = !(nowItem && typeof nowItem.text === "string" && nowItem.presence === "here");
      }, 1400);
    }
  });

  nowDownloadBtn.addEventListener("click", () => {
    if (nowItem) downloadRaw(nowItem);
  });

  sendBtn.addEventListener("click", () => {
    sendPlainText(sendText.value, true);
  });

  pasteSendBtn.addEventListener("click", async () => {
    if (!navigator.clipboard || !navigator.clipboard.readText) {
      showStatus(sendStatus, "Clipboard read unavailable here. Paste into the box and tap Send text.", true);
      sendText.focus();
      return;
    }
    try {
      const clip = await navigator.clipboard.readText();
      if (!clip) {
        showStatus(sendStatus, "Phone clipboard is empty.", true);
        return;
      }
      await sendPlainText(clip, false);
    } catch (_) {
      showStatus(sendStatus, "Browser blocked clipboard read. Paste into the box and tap Send text.", true);
      sendText.focus();
    }
  });

  photoInput.addEventListener("change", () => {
    const file = photoInput.files && photoInput.files[0];
    if (file) sendImageFile(file);
  });

  searchInput.addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      runSearch(false).catch(() => {});
    }, 150);
  });

  kindBar.addEventListener("click", (ev) => {
    const btn = ev.target.closest("button[data-kind]");
    if (!btn) return;
    activeKind = btn.dataset.kind || "";
    for (const el of kindBar.querySelectorAll("button[data-kind]")) {
      el.classList.toggle("active", el === btn);
    }
    runSearch(false).catch(() => {});
  });

  loadMoreBtn.addEventListener("click", () => {
    runSearch(true).catch(() => {});
  });

  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible" && token && !mainView.hidden) {
      loadNow().catch(() => {});
    }
  });

  function bootstrap() {
    let initial = "";
    const hash = window.location.hash || "";
    if (hash.startsWith("#token=")) {
      history.replaceState(null, "", window.location.pathname + window.location.search);
      const rawParam = hash.slice("#token=".length).split("&")[0];
      try {
        initial = decodeURIComponent(rawParam);
      } catch (_) {
        showStatus(authError, "Malformed setup link token.", true);
        return;
      }
    } else {
      try {
        initial = localStorage.getItem(STORAGE_KEY) || "";
      } catch (_) {
        initial = "";
      }
    }
    if (initial) {
      connectWith(initial);
    }
  }

  bootstrap();
})();
