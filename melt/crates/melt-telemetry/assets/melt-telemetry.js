// Melt browser telemetry. One ES module, no build step, no vendor SDK.
// Load it with <script type="module" src="/telemetry/melt-telemetry.js"></script>.
// It sends page-load, navigation, API-call and uncaught-error spans as OTLP/HTTP JSON to the same-origin
// endpoint on the Melt app. The server decides the tenant and the principal from the session. Nothing here does.
const ENDPOINT = "/telemetry/v1/traces";
const FLUSH_MS = 1000;
const MAX_QUEUE = 50;

const nativeFetch = window.fetch.bind(window);
const hex = (bytes) => {
  const a = new Uint8Array(bytes);
  crypto.getRandomValues(a);
  return Array.from(a, (b) => b.toString(16).padStart(2, "0")).join("");
};
const nano = (ms) => (BigInt(Math.round((performance.timeOrigin + ms) * 1000)) * 1000n).toString();
const str = (key, value) => ({ key, value: { stringValue: String(value) } });
const int = (key, value) => ({ key, value: { intValue: String(value) } });

const traceId = hex(16);
const pageSpanId = hex(8);
let queue = [];
let timer = null;

function enqueue(span) {
  queue.push(span);
  if (queue.length >= MAX_QUEUE) {
    flush();
  } else if (timer === null) {
    timer = setTimeout(flush, FLUSH_MS);
  }
}

function flush() {
  if (timer !== null) {
    clearTimeout(timer);
    timer = null;
  }
  if (queue.length === 0) return Promise.resolve();
  const spans = queue;
  queue = [];
  const body = JSON.stringify({
    resourceSpans: [
      {
        resource: { attributes: [str("service.name", "melt-browser")] },
        scopeSpans: [{ scope: { name: "melt-telemetry.js" }, spans }],
      },
    ],
  });
  // The native fetch is used so a telemetry post is never traced as an API call.
  return nativeFetch(ENDPOINT, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body,
    keepalive: true,
    credentials: "same-origin",
  }).catch(() => {});
}

function span(name, kind, startMs, endMs, attributes, error, id, parent) {
  const s = {
    traceId,
    spanId: id || hex(8),
    parentSpanId: parent === undefined ? pageSpanId : parent,
    name,
    kind,
    startTimeUnixNano: nano(startMs),
    endTimeUnixNano: nano(Math.max(endMs, startMs)),
    attributes,
    status: error ? { code: 2, message: error } : { code: 1 },
  };
  if (!s.parentSpanId) delete s.parentSpanId;
  enqueue(s);
}

const path = () => location.pathname;

// Page load: one root span for the page, sent once the load event has finished.
function pageLoad() {
  const nav = performance.getEntriesByType("navigation")[0];
  const end = nav && nav.loadEventEnd > 0 ? nav.loadEventEnd : performance.now();
  const attrs = [str("url.path", path()), str("superfield.client.page", path())];
  if (nav) attrs.push(str("browser.navigation.type", nav.type));
  span("browser.page_load", 1, 0, end, attrs, null, pageSpanId, "");
}
if (document.readyState === "complete") setTimeout(pageLoad, 0);
else addEventListener("load", () => setTimeout(pageLoad, 0), { once: true });

// Navigation inside the page: history changes and hash changes.
let lastPath = path() + location.hash;
function navigated(kind) {
  const now = performance.now();
  const to = path() + location.hash;
  if (to === lastPath) return;
  lastPath = to;
  span("browser.navigation", 1, now, now, [str("url.path", path()), str("browser.navigation.type", kind)], null);
}
for (const method of ["pushState", "replaceState"]) {
  const original = history[method].bind(history);
  history[method] = (...args) => {
    const result = original(...args);
    navigated(method);
    return result;
  };
}
addEventListener("popstate", () => navigated("popstate"));
addEventListener("hashchange", () => navigated("hashchange"));

// API calls: every same-origin fetch carries a W3C traceparent, so the server span joins this span.
window.fetch = function meltFetch(input, init) {
  const url = new URL(input instanceof Request ? input.url : String(input), location.href);
  if (url.origin !== location.origin) return nativeFetch(input, init);
  const method = ((init && init.method) || (input instanceof Request && input.method) || "GET").toUpperCase();
  const id = hex(8);
  const headers = new Headers((init && init.headers) || (input instanceof Request ? input.headers : undefined));
  headers.set("traceparent", "00-" + traceId + "-" + id + "-01");
  const start = performance.now();
  const attrs = (status) => {
    const a = [str("http.request.method", method), str("url.path", url.pathname)];
    if (status) a.push(int("http.response.status_code", status));
    return a;
  };
  return nativeFetch(input, Object.assign({}, init, { headers })).then(
    (res) => {
      span("browser.api_call", 3, start, performance.now(), attrs(res.status), res.status >= 500 ? "HTTP " + res.status : null, id);
      return res;
    },
    (err) => {
      span("browser.api_call", 3, start, performance.now(), attrs(0), "fetch failed", id);
      throw err;
    },
  );
};

// Uncaught errors and unhandled promise rejections.
function errored(type, message) {
  const now = performance.now();
  span(
    "browser.error",
    1,
    now,
    now,
    [str("url.path", path()), str("exception.type", type), str("exception.message", message)],
    type,
  );
  flush();
}
addEventListener("error", (e) => errored((e.error && e.error.name) || "Error", e.message || "error"));
addEventListener("unhandledrejection", (e) => {
  const r = e.reason;
  errored((r && r.name) || "UnhandledRejection", (r && r.message) || String(r));
});

addEventListener("pagehide", flush);
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden") flush();
});

export { flush, traceId };
window.meltTelemetry = { flush, traceId };
