const SHARE_CACHE_NAME = "shelf-share-handoff-v1";
const SHARE_KEY_PREFIX = "/__share_pending/";
const LEGACY_SHARE_KEY = "/__share_pending";
const SHARE_MAX_AGE_MS = 60 * 60 * 1000;
const MAX_SHARE_MEDIA_BYTES = 16 * 1024 * 1024;
const ALLOWED_IMAGE_MIMES = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

function makeShareId() {
  if (self.crypto && typeof self.crypto.randomUUID === "function") {
    return self.crypto.randomUUID();
  }
  return `${Date.now()}-${Math.random().toString(36).slice(2, 10)}`;
}

function shareKeyFor(shareId) {
  return `${SHARE_KEY_PREFIX}${encodeURIComponent(shareId)}`;
}

function encodeMetaHeader(value) {
  return encodeURIComponent(String(value || "").slice(0, 4000));
}

async function pruneExpiredShares(cache, nowMs) {
  try {
    const keys = await cache.keys();
    for (const req of keys) {
      let pathname = "";
      try {
        pathname = new URL(req.url).pathname;
      } catch (_) {
        continue;
      }
      if (!pathname.startsWith(SHARE_KEY_PREFIX) && pathname !== LEGACY_SHARE_KEY) {
        continue;
      }
      const resp = await cache.match(req);
      if (!resp) continue;
      const rawCreated = Number(resp.headers.get("X-Share-Created-At"));
      if (!Number.isFinite(rawCreated) || rawCreated <= 0 || nowMs - rawCreated > SHARE_MAX_AGE_MS) {
        await cache.delete(req);
      }
    }
  } catch (_) {
    // Best-effort cleanup; do not block storing a new share.
  }
}

async function storeShareError(shareId, message, nowMs) {
  const cache = await caches.open(SHARE_CACHE_NAME);
  await cache.put(
    shareKeyFor(shareId),
    new Response(JSON.stringify({ kind: "error", error: message }), {
      headers: {
        "Content-Type": "application/json; charset=utf-8",
        "X-Share-Kind": "error",
        "X-Share-Created-At": String(nowMs),
      },
    }),
  );
}

async function handleSharePost(request) {
  const shareId = makeShareId();
  const nowMs = Date.now();
  const redirectUrl = `/?shared=${encodeURIComponent(shareId)}`;
  try {
    const form = await request.formData();
    const rawTitle = form.get("title");
    const rawText = form.get("text");
    const rawUrl = form.get("url");
    const title = typeof rawTitle === "string" ? rawTitle : "";
    const text = typeof rawText === "string" ? rawText : "";
    const url = typeof rawUrl === "string" ? rawUrl : "";

    const media = form.getAll("media").find((entry) => entry && typeof entry !== "string" && entry.size > 0);
    const cache = await caches.open(SHARE_CACHE_NAME);
    await pruneExpiredShares(cache, nowMs);

    if (media) {
      const mime = String(media.type || "").toLowerCase();
      if (media.size > MAX_SHARE_MEDIA_BYTES) {
        await storeShareError(shareId, "Shared image exceeds the 16 MB limit.", nowMs);
        return Response.redirect(redirectUrl, 303);
      }
      if (mime && !ALLOWED_IMAGE_MIMES.has(mime)) {
        await storeShareError(shareId, `Unsupported shared image type (${mime}).`, nowMs);
        return Response.redirect(redirectUrl, 303);
      }
      await cache.put(
        shareKeyFor(shareId),
        new Response(media, {
          headers: {
            "Content-Type": mime || "application/octet-stream",
            "X-Share-Kind": "image",
            "X-Share-Created-At": String(nowMs),
            "X-Share-Name": encodeMetaHeader(media.name || "Shared image"),
            "X-Share-Title": encodeMetaHeader(title),
            "X-Share-Text": encodeMetaHeader(text),
            "X-Share-Url": encodeMetaHeader(url),
          },
        }),
      );
      return Response.redirect(redirectUrl, 303);
    }

    await cache.put(
      shareKeyFor(shareId),
      new Response(JSON.stringify({ kind: "text", title, text, url }), {
        headers: {
          "Content-Type": "application/json; charset=utf-8",
          "X-Share-Kind": "text",
          "X-Share-Created-At": String(nowMs),
        },
      }),
    );
    return Response.redirect(redirectUrl, 303);
  } catch (_) {
    try {
      await storeShareError(shareId, "Could not read shared payload.", nowMs);
    } catch (_) {
      // Fall through to redirect with error flag.
    }
    return Response.redirect(`${redirectUrl}&share_error=1`, 303);
  }
}

self.addEventListener("install", () => {
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(self.clients.claim());
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "POST") return;
  let parsed;
  try {
    parsed = new URL(req.url);
  } catch (_) {
    return;
  }
  if (parsed.origin !== self.location.origin || parsed.pathname !== "/share") {
    return;
  }
  event.respondWith(handleSharePost(req));
});
