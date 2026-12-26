(() => {
  "use strict";

  const STORAGE_KEY = "shelf_inbox_token_v1";
  const SHARE_CACHE_NAME = "shelf-share-handoff-v1";
  const SHARE_KEY_PREFIX = "/__share_pending/";
  const LEGACY_SHARE_KEY = "/__share_pending";
  const SHARE_MAX_AGE_MS = 60 * 60 * 1000;
  const MAX_SHARE_TITLE_CHARS = 200;
  const PERMANENT_SHARE_STATUSES = new Set([400, 413, 415]);
  const MAX_UPLOAD_BYTES = 16 * 1024 * 1024;
  const ALLOWED_IMAGE_MIMES = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);
  const SSE_BACKOFF_MS = [1000, 2000, 5000, 15000];
  const SSE_IDLE_TIMEOUT_MS = 60_000;
  const LIVE_REFRESH_EVENTS = new Set(["stored", "erased", "handoff_offered"]);

  let token = "";
  let deviceScope = "read-write";
  let capabilities = new Set();
  let nowItem = null;
  let activeKind = "";
  let searchMode = "hybrid";
  let nextCursor = null;
  let searchTimer = null;
  let searchGen = 0;
  let nowGen = 0;
  let nowThumbUrl = null;
  const listThumbUrls = new Set();
  const renderedIds = new Set();

  let pendingShare = false;
  let pendingShareError = false;
  let preferredShareId = "";
  let shareInFlight = false;

  let sseController = null;
  let sseReconnectTimer = null;
  let sseRefreshTimer = null;
  let sseBackoffIndex = 0;
  let sseDisabled = false;
  let lastEventId = "";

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
  const modeBar = $("mode-bar");
  const listStatus = $("list-status");
  const clipList = $("clip-list");
  const loadMoreBtn = $("load-more-btn");

  function registerServiceWorker() {
    if ("serviceWorker" in navigator) {
      navigator.serviceWorker.register("/sw.js").catch(() => {});
    }
  }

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

  function decodeMetaHeader(raw) {
    if (!raw) return "";
    try {
      return decodeURIComponent(raw);
    } catch (_) {
      return raw;
    }
  }

  function sanitizeShareTitle(raw) {
    if (typeof raw !== "string") return "";
    const cleaned = raw
      .replace(/[\u0000-\u001F\u007F-\u009F]+/g, " ")
      .replace(/\s+/g, " ")
      .trim();
    return Array.from(cleaned).slice(0, MAX_SHARE_TITLE_CHARS).join("").trim();
  }

  function inferCapabilitiesFromScope(scope) {
    if (scope === "write-only") return ["clip:write"];
    if (scope === "read-only") return ["now:read", "search:read", "events:subscribe"];
    return ["now:read", "search:read", "clip:write", "events:subscribe"];
  }

  function applyCapabilities(list, scopeFallback) {
    if (Array.isArray(list)) {
      capabilities = new Set(list.filter((c) => typeof c === "string"));
    } else if (scopeFallback) {
      capabilities = new Set(inferCapabilitiesFromScope(scopeFallback));
    }
    nowSection.hidden = !capabilities.has("now:read");
    sendSection.hidden = !capabilities.has("clip:write");
    historySection.hidden = !capabilities.has("search:read");
  }

  async function clearShareCache() {
    if (!("caches" in window)) return;
    try {
      await caches.delete(SHARE_CACHE_NAME);
    } catch (_) {
      // Ignore cache deletion errors.
    }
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

  function formatActor(actor) {
    if (!actor) return "";
    if (typeof actor === "string") return actor.trim();
    if (typeof actor === "object") {
      const kind = typeof actor.kind === "string" ? actor.kind.trim() : "";
      const name = typeof actor.name === "string" ? actor.name.trim() : "";
      if (kind && name) return `${kind}:${name}`;
      return name || kind;
    }
    return "";
  }

  function provenanceText(item) {
    const parts = [];
    if (typeof item.from_device === "string" && item.from_device.trim()) {
      parts.push(item.from_device.trim());
    }
    const actor = formatActor(item.actor);
    if (actor) {
      parts.push(actor);
    }
    return parts.join(" · ");
  }

  function isMeaningHit(item) {
    if (!item || typeof item !== "object") return false;
    return (
      item.from_meaning === true ||
      item.match_source === "meaning" ||
      item.match === "meaning" ||
      item.source === "meaning" ||
      typeof item.score === "number"
    );
  }

  function renderMetaInto(container, item, opts = {}) {
    container.textContent = "";
    const leading = [];
    if (item.source_app) leading.push(item.source_app);
    else if (item.kind) leading.push(item.kind);
    if (item.site) leading.push(item.site);

    const trailing = [];
    const age = formatAge(item.updated_at_ms);
    if (age) trailing.push(age);
    if (item.kind === "image" && item.byte_size) trailing.push(formatBytes(item.byte_size));

    const prov = provenanceText(item);
    const meaning = Boolean(opts.meaning || isMeaningHit(item));

    let wrote = false;
    const appendSep = () => {
      if (wrote) container.appendChild(document.createTextNode(" · "));
      wrote = true;
    };

    if (leading.length > 0) {
      appendSep();
      container.appendChild(document.createTextNode(leading.join(" · ")));
    }
    if (prov) {
      appendSep();
      const provBtn = document.createElement("button");
      provBtn.type = "button";
      provBtn.className = "meta-prov";
      provBtn.textContent = prov;
      provBtn.title = "Copy provenance";
      provBtn.addEventListener("click", async (ev) => {
        ev.stopPropagation();
        const ok = await copyString(prov);
        provBtn.textContent = ok ? "copied" : prov;
        setTimeout(() => {
          provBtn.textContent = prov;
        }, 1200);
      });
      container.appendChild(provBtn);
    }
    if (trailing.length > 0) {
      appendSep();
      container.appendChild(document.createTextNode(trailing.join(" · ")));
    }
    if (meaning) {
      appendSep();
      const tag = document.createElement("span");
      tag.className = "meta-meaning";
      tag.textContent = "meaning";
      container.appendChild(tag);
    }
  }

  function meaningStatusNote(status) {
    switch (status) {
      case "no_vectors_indexed":
        return "Exact matches shown (no vectors indexed).";
      case "sense_unavailable":
        return "Exact matches shown (meaning search unavailable).";
      case "model_mismatch":
        return "Exact matches shown (meaning index needs rebuild).";
      default:
        return "Exact matches shown (meaning search degraded).";
    }
  }

  async function apiFetch(path, options = {}) {
    const headers = new Headers(options.headers || {});
    headers.set("Authorization", `Bearer ${token}`);
    const res = await fetch(path, { ...options, headers, cache: "no-store" });
    if (res.status === 401) {
      disconnect("Token rejected or revoked. Paste a valid device token.", { clearShareCache: false });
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

  function renderNow(data, gen) {
    nowItem = data.item || null;
    if (data.device) {
      deviceMeta.textContent = data.device;
      deviceMeta.hidden = false;
    }
    if (data.scope) {
      deviceScope = data.scope;
    }
    if (Array.isArray(data.capabilities) || capabilities.size === 0) {
      applyCapabilities(data.capabilities, data.scope || deviceScope);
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

    renderMetaInto(nowMeta, nowItem);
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

  async function loadMe() {
    const res = await apiFetch("/me");
    if (res.status === 404 || res.status === 405) {
      return null;
    }
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return res.json();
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
      applyCapabilities(err.capabilities, err.scope || "write-only");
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

  function buildClipRow(item, gen, opts = {}) {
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
    renderMetaInto(meta, item, opts);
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
    if (!capabilities.has("search:read")) return;
    const gen = ++searchGen;
    const params = new URLSearchParams();
    const q = searchInput.value.trim();
    if (q) {
      params.set("q", q);
      params.set("mode", searchMode);
    }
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
      renderedIds.clear();
      clipList.textContent = "";
    }

    let rendered = 0;
    for (const item of data.items || []) {
      if (item && item.id) {
        if (renderedIds.has(item.id)) continue;
        renderedIds.add(item.id);
      }
      clipList.appendChild(buildClipRow(item, gen, { meaning: isMeaningHit(item) }));
      rendered += 1;
    }
    if (!append && Array.isArray(data.meaning_items)) {
      for (const hit of data.meaning_items) {
        if (!hit) continue;
        if (hit.id) {
          if (renderedIds.has(hit.id)) continue;
          renderedIds.add(hit.id);
        }
        clipList.appendChild(buildClipRow(hit, gen, { meaning: true }));
        rendered += 1;
      }
    }

    nextCursor = data.next_cursor || null;
    loadMoreBtn.hidden = !data.has_more;

    const degraded =
      q &&
      searchMode === "hybrid" &&
      typeof data.meaning_status === "string" &&
      data.meaning_status !== "ok";

    if (!append && rendered === 0) {
      const base = q ? "No matching clips." : "No clips yet.";
      listStatus.textContent = degraded ? `${base} ${meaningStatusNote(data.meaning_status)}` : base;
      listStatus.hidden = false;
    } else if (!append && degraded) {
      listStatus.textContent = meaningStatusNote(data.meaning_status);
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
      const refreshes = [];
      if (capabilities.has("now:read")) refreshes.push(loadNow());
      if (capabilities.has("search:read")) refreshes.push(runSearch(false));
      if (refreshes.length > 0) await Promise.all(refreshes);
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
      const refreshes = [];
      if (capabilities.has("now:read")) refreshes.push(loadNow());
      if (capabilities.has("search:read")) refreshes.push(runSearch(false));
      if (refreshes.length > 0) await Promise.all(refreshes);
    } catch (err) {
      if (err && err.message !== "Unauthorized") {
        showStatus(sendStatus, "Could not upload photo.", true);
      }
    } finally {
      photoInput.value = "";
    }
  }

  function clearSharedQueryParams() {
    const url = new URL(window.location.href);
    if (!url.searchParams.has("shared") && !url.searchParams.has("share_error")) {
      return;
    }
    url.searchParams.delete("shared");
    url.searchParams.delete("share_error");
    history.replaceState(null, "", url.pathname + url.search + url.hash);
  }

  async function collectQueuedShares(cache, nowMs, preferredId) {
    const keys = await cache.keys();
    const entries = [];
    for (const request of keys) {
      let pathname = "";
      try {
        pathname = new URL(request.url).pathname;
      } catch (_) {
        continue;
      }
      let shareId = "";
      if (pathname.startsWith(SHARE_KEY_PREFIX)) {
        shareId = decodeMetaHeader(pathname.slice(SHARE_KEY_PREFIX.length));
      } else if (pathname !== LEGACY_SHARE_KEY) {
        continue;
      }
      const response = await cache.match(request);
      if (!response) continue;
      const rawCreated = Number(response.headers.get("X-Share-Created-At"));
      const createdAt = Number.isFinite(rawCreated) && rawCreated > 0 ? rawCreated : 0;
      if (createdAt > 0 && nowMs - createdAt > SHARE_MAX_AGE_MS) {
        await cache.delete(request);
        continue;
      }
      entries.push({ request, response, shareId, createdAt });
    }
    entries.sort((a, b) => {
      const aPreferred = preferredId && a.shareId === preferredId ? 0 : 1;
      const bPreferred = preferredId && b.shareId === preferredId ? 0 : 1;
      if (aPreferred !== bPreferred) return aPreferred - bPreferred;
      return a.createdAt - b.createdAt;
    });
    return entries;
  }

  async function consumePendingShare() {
    if (shareInFlight || !token || !capabilities.has("clip:write")) return;
    shareInFlight = true;
    const hadShareErrorParam = pendingShareError;
    const targetShareId = preferredShareId;
    pendingShare = false;
    pendingShareError = false;
    preferredShareId = "";
    try {
      clearSharedQueryParams();
      if (!("caches" in window)) {
        if (hadShareErrorParam) {
          showStatus(sendStatus, "Could not receive shared item in this browser.", true);
        }
        return;
      }
      const cache = await caches.open(SHARE_CACHE_NAME);
      const entries = await collectQueuedShares(cache, Date.now(), targetShareId);
      if (entries.length === 0) {
        if (hadShareErrorParam) {
          showStatus(sendStatus, "Could not read shared payload.", true);
        }
        return;
      }

      let uploadedCount = 0;
      let lastShortId = "";
      let keptForRetry = false;
      for (const entry of entries) {
        const cached = entry.response;
        const kind = cached.headers.get("X-Share-Kind") || "";
        if (kind === "error") {
          const body = await cached.json().catch(() => ({}));
          await cache.delete(entry.request);
          showStatus(sendStatus, body.error || "Could not process shared item.", true);
          continue;
        }

        const idemKey = entry.shareId
          ? `share-${entry.shareId.replace(/[^A-Za-z0-9._-]/g, "_")}`.slice(0, 120)
          : randomKey();

        showStatus(sendStatus, "Sending shared item…", false);
        let res;
        try {
          if (kind === "image") {
            const blob = await cached.blob();
            if (blob.size > MAX_UPLOAD_BYTES) {
              await cache.delete(entry.request);
              showStatus(sendStatus, "Shared image exceeds the 16 MB limit.", true);
              continue;
            }
            const name = decodeMetaHeader(cached.headers.get("X-Share-Name")) || "Shared image";
            const title = sanitizeShareTitle(decodeMetaHeader(cached.headers.get("X-Share-Title")));
            const text = decodeMetaHeader(cached.headers.get("X-Share-Text"));
            const url = decodeMetaHeader(cached.headers.get("X-Share-Url"));

            const form = new FormData();
            form.append("media", blob, name);
            if (title) form.append("title", title);
            if (text) form.append("text", text);
            const safeUrl = safeHttpUrl(url);
            if (safeUrl) form.append("url", safeUrl);

            res = await apiFetch("/clip", {
              method: "POST",
              headers: {
                "X-Shelf-Idempotency-Key": idemKey,
              },
              body: form,
            });
          } else {
            const body = await cached.json().catch(() => ({}));
            const title = sanitizeShareTitle(body.title);
            const text = typeof body.text === "string" ? body.text.trim() : "";
            const rawUrl = typeof body.url === "string" ? body.url.trim() : "";
            const validUrl = safeHttpUrl(rawUrl);

            let combined = text;
            if (rawUrl && (!combined || !combined.includes(rawUrl))) {
              combined = combined ? `${combined}\n${rawUrl}` : rawUrl;
            }
            if (!combined) combined = title;
            if (!combined) {
              await cache.delete(entry.request);
              showStatus(sendStatus, "Shared item was empty.", true);
              continue;
            }

            const payload = { text: combined };
            if (title) payload.title = title;
            if (validUrl) payload.url = validUrl;

            res = await apiFetch("/clip", {
              method: "POST",
              headers: {
                "Content-Type": "application/json; charset=utf-8",
                "X-Shelf-Idempotency-Key": idemKey,
              },
              body: JSON.stringify(payload),
            });
          }
        } catch (err) {
          if (err && err.message === "Unauthorized") {
            return;
          }
          keptForRetry = true;
          showStatus(sendStatus, "Could not upload shared item yet; kept for retry.", true);
          break;
        }

        if (res.ok) {
          await cache.delete(entry.request);
          const data = await res.json().catch(() => ({}));
          uploadedCount += 1;
          lastShortId = data && data.item && data.item.short_id ? data.item.short_id : lastShortId;
          continue;
        }

        const err = await res.json().catch(() => ({}));
        if (PERMANENT_SHARE_STATUSES.has(res.status)) {
          await cache.delete(entry.request);
          showStatus(sendStatus, err.message || `Share failed (HTTP ${res.status})`, true);
          continue;
        }
        keptForRetry = true;
        showStatus(
          sendStatus,
          err.message || `Share failed (HTTP ${res.status}); kept for retry.`,
          true,
        );
        if (res.status === 429 || res.status >= 500) {
          break;
        }
      }

      if (uploadedCount > 0) {
        if (!keptForRetry) {
          const summary = uploadedCount === 1
            ? `Shared to Shelf${lastShortId ? ` · ${lastShortId}` : ""}`
            : `Shared ${uploadedCount} items to Shelf`;
          showStatus(sendStatus, summary, false);
        }
        const refreshes = [];
        if (capabilities.has("now:read")) refreshes.push(loadNow());
        if (capabilities.has("search:read")) refreshes.push(runSearch(false));
        if (refreshes.length > 0) await Promise.all(refreshes);
      }
    } finally {
      shareInFlight = false;
    }
  }

  function stopSse() {
    if (sseReconnectTimer) {
      clearTimeout(sseReconnectTimer);
      sseReconnectTimer = null;
    }
    if (sseRefreshTimer) {
      clearTimeout(sseRefreshTimer);
      sseRefreshTimer = null;
    }
    if (sseController) {
      sseController.abort();
      sseController = null;
    }
  }

  function scheduleSseReconnect() {
    if (sseReconnectTimer || !token || document.hidden || sseDisabled || !capabilities.has("events:subscribe")) {
      return;
    }
    const delay = SSE_BACKOFF_MS[Math.min(sseBackoffIndex, SSE_BACKOFF_MS.length - 1)];
    sseBackoffIndex = Math.min(sseBackoffIndex + 1, SSE_BACKOFF_MS.length - 1);
    sseReconnectTimer = setTimeout(() => {
      sseReconnectTimer = null;
      connectSse();
    }, delay);
  }

  function scheduleLiveRefresh(eventName, rawData) {
    if (eventName === "handoff_offered") {
      let actorName = "another device";
      if (rawData) {
        try {
          const payload = JSON.parse(rawData);
          if (payload && typeof payload.actor_name === "string" && payload.actor_name.trim()) {
            actorName = payload.actor_name.trim();
          }
        } catch (_) {
          // Ignore non-JSON event bodies.
        }
      }
      showStatus(sendStatus, `Offer ready from ${actorName}`, false);
    }
    if (sseRefreshTimer) return;
    sseRefreshTimer = setTimeout(() => {
      sseRefreshTimer = null;
      if (!token || document.hidden) return;
      if (capabilities.has("now:read")) loadNow().catch(() => {});
      if (capabilities.has("search:read")) runSearch(false).catch(() => {});
    }, 120);
  }

  function dispatchSseFrame(frame) {
    if (!frame.data && !frame.event) return;
    let eventName = frame.event || "";
    if (!eventName && frame.data) {
      try {
        const parsed = JSON.parse(frame.data);
        if (parsed && typeof parsed.event === "string") eventName = parsed.event;
        else if (parsed && typeof parsed.type === "string") eventName = parsed.type;
      } catch (_) {
        // Plain text payload.
      }
    }
    if (eventName === "reset") {
      let nextSeq = "";
      if (frame.data) {
        try {
          const payload = JSON.parse(frame.data);
          if (
            payload &&
            (typeof payload.current_seq === "number" || typeof payload.current_seq === "string")
          ) {
            nextSeq = String(payload.current_seq);
          }
        } catch (_) {
          // Ignore non-JSON reset payloads.
        }
      }
      lastEventId = nextSeq;
      scheduleLiveRefresh("reset", frame.data);
      return;
    }
    if (frame.id) lastEventId = frame.id;
    if (LIVE_REFRESH_EVENTS.has(eventName)) {
      scheduleLiveRefresh(eventName, frame.data);
    }
  }

  async function connectSse() {
    if (!token || document.hidden || sseDisabled || sseController || !capabilities.has("events:subscribe")) {
      return;
    }
    const controller = new AbortController();
    sseController = controller;
    const headers = new Headers({
      Accept: "text/event-stream",
      Authorization: `Bearer ${token}`,
    });
    if (lastEventId) {
      headers.set("Last-Event-ID", lastEventId);
    }

    let res;
    try {
      res = await fetch("/events", {
        method: "GET",
        headers,
        cache: "no-store",
        signal: controller.signal,
      });
    } catch (_) {
      if (sseController === controller) {
        sseController = null;
        scheduleSseReconnect();
      }
      return;
    }

    if (sseController !== controller) return;

    if (res.status === 401) {
      disconnect("Token rejected or revoked. Paste a valid device token.", { clearShareCache: false });
      return;
    }
    if (res.status === 403 || res.status === 404 || res.status === 405) {
      sseDisabled = true;
      sseController = null;
      return;
    }
    if (!res.ok || !res.body) {
      sseController = null;
      scheduleSseReconnect();
      return;
    }

    sseBackoffIndex = 0;
    const reader = res.body.getReader();
    const decoder = new TextDecoder("utf-8");
    let buffer = "";
    let event = "";
    let id = "";
    let dataLines = [];
    let idleTimer = null;
    const resetIdleTimer = () => {
      if (idleTimer) clearTimeout(idleTimer);
      idleTimer = setTimeout(() => controller.abort(), SSE_IDLE_TIMEOUT_MS);
    };
    const clearIdleTimer = () => {
      if (idleTimer) {
        clearTimeout(idleTimer);
        idleTimer = null;
      }
    };

    try {
      resetIdleTimer();
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        resetIdleTimer();
        buffer += decoder.decode(value, { stream: true });
        let nl;
        while ((nl = buffer.indexOf("\n")) !== -1) {
          let line = buffer.slice(0, nl);
          buffer = buffer.slice(nl + 1);
          if (line.endsWith("\r")) line = line.slice(0, -1);
          if (line === "") {
            dispatchSseFrame({ event, id, data: dataLines.join("\n") });
            event = "";
            id = "";
            dataLines = [];
            continue;
          }
          if (line.startsWith(":")) continue;
          const colon = line.indexOf(":");
          const field = colon === -1 ? line : line.slice(0, colon);
          let val = colon === -1 ? "" : line.slice(colon + 1);
          if (val.startsWith(" ")) val = val.slice(1);
          if (field === "event") event = val;
          else if (field === "id") id = val;
          else if (field === "data") dataLines.push(val);
        }
      }
    } catch (_) {
      // Aborted or network dropped; reconnect below if still active.
    } finally {
      clearIdleTimer();
      try {
        reader.releaseLock();
      } catch (_) {
        // Ignore already-released reader.
      }
      if (sseController === controller) {
        sseController = null;
        scheduleSseReconnect();
      }
    }
  }

  function disconnect(message, options = {}) {
    stopSse();
    token = "";
    capabilities = new Set();
    lastEventId = "";
    sseBackoffIndex = 0;
    sseDisabled = false;
    nowItem = null;
    nextCursor = null;
    nowGen += 1;
    searchGen += 1;
    revokeNowThumb();
    clearListThumbUrls();
    renderedIds.clear();
    if (options.clearShareCache) {
      clearShareCache();
    }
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
    stopSse();
    sseDisabled = false;
    sseBackoffIndex = 0;
    capabilities = new Set();
    token = cleaned;
    connectBtn.disabled = true;
    showStatus(authError, "", false);
    try {
      const me = await loadMe();
      if (me) {
        if (me.device) {
          deviceMeta.textContent = me.device;
          deviceMeta.hidden = false;
        }
        if (me.scope) deviceScope = me.scope;
        applyCapabilities(me.capabilities, me.scope);
        if (capabilities.has("now:read")) {
          await loadNow();
        }
      } else {
        await loadNow();
      }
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
      if (capabilities.has("search:read")) {
        await runSearch(false);
      }
      if (capabilities.has("clip:write")) {
        await consumePendingShare();
      } else if (pendingShare) {
        clearSharedQueryParams();
        pendingShare = false;
        pendingShareError = false;
        preferredShareId = "";
        showStatus(sendStatus, "This device token cannot upload shared clips.", true);
      }
      if (capabilities.has("events:subscribe")) {
        connectSse();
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

  disconnectBtn.addEventListener("click", () => disconnect("", { clearShareCache: true }));

  refreshBtn.addEventListener("click", () => {
    if (!token) return;
    if (capabilities.has("now:read")) loadNow().catch(() => {});
    if (capabilities.has("search:read")) runSearch(false).catch(() => {});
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

  modeBar.addEventListener("click", (ev) => {
    const btn = ev.target.closest("button[data-mode]");
    if (!btn) return;
    const next = btn.dataset.mode === "exact" ? "exact" : "hybrid";
    if (next === searchMode) return;
    searchMode = next;
    for (const el of modeBar.querySelectorAll("button[data-mode]")) {
      const active = el === btn;
      el.classList.toggle("active", active);
      el.setAttribute("aria-pressed", active ? "true" : "false");
    }
    if (searchInput.value.trim()) {
      runSearch(false).catch(() => {});
    }
  });

  loadMoreBtn.addEventListener("click", () => {
    runSearch(true).catch(() => {});
  });

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      stopSse();
      return;
    }
    if (token && !mainView.hidden) {
      if (capabilities.has("now:read")) loadNow().catch(() => {});
      if (capabilities.has("events:subscribe")) connectSse();
    }
  });

  function bootstrap() {
    registerServiceWorker();
    const params = new URLSearchParams(window.location.search);
    if (params.has("shared") || params.has("share_error")) {
      pendingShare = true;
      pendingShareError = params.has("share_error");
      preferredShareId = params.get("shared") || "";
    }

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
    } else if (pendingShare) {
      showStatus(authError, "Connect this phone to finish sending the shared item.", false);
    }
  }

  bootstrap();
})();
