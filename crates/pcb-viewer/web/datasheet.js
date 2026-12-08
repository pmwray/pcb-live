// Datasheet reading for part tables (SPEC 14.8a). pcb-viewer's wasm hands
// this file a dropped PDF's bytes; pdf.js extracts its text, one string per
// page with a line break per text line, and the pages are kept in
// IndexedDB per part number, so each datasheet is read once. The viewer
// splits, ranks and drafts; nothing here sees the board.
//
// Messages to the listener are JSON: Progress { request_id, text },
// Pages { request_id, key, name, pages: [{ page, text }], index },
// Missing { request_id, key }, Error { request_id, message }.
(function () {
  "use strict";

  // Pinned to a release, as WebLLM is.
  const PDFJS = "https://cdn.jsdelivr.net/npm/pdfjs-dist@4.10.38/build/pdf.min.mjs";
  const PDFJS_WORKER = "https://cdn.jsdelivr.net/npm/pdfjs-dist@4.10.38/build/pdf.worker.min.mjs";
  const DB = "pcb-live-datasheets";
  const STORE = "datasheets";

  let listener = null;
  let pdfjs = null;

  function send(type, payload) {
    if (listener) listener(JSON.stringify({ type, payload }));
  }

  function db() {
    return new Promise((resolve, reject) => {
      const r = indexedDB.open(DB, 1);
      r.onupgradeneeded = () => r.result.createObjectStore(STORE);
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => reject(r.error);
    });
  }

  async function get(key) {
    const d = await db();
    return new Promise((resolve, reject) => {
      const r = d.transaction(STORE).objectStore(STORE).get(key);
      r.onsuccess = () => resolve(r.result ?? null);
      r.onerror = () => reject(r.error);
    });
  }

  async function put(key, value) {
    const d = await db();
    return new Promise((resolve, reject) => {
      const t = d.transaction(STORE, "readwrite");
      t.objectStore(STORE).put(value, key);
      t.oncomplete = () => resolve();
      t.onerror = () => reject(t.error);
    });
  }

  // One page's text: items joined, a line break at each end of line (or
  // when the baseline moves).
  function pageText(content) {
    let out = "";
    let lastY = null;
    for (const it of content.items) {
      if (typeof it.str !== "string") continue;
      const y = it.transform ? it.transform[5] : null;
      if (lastY !== null && y !== null && Math.abs(y - lastY) > 2 && !out.endsWith("\n")) out += "\n";
      out += it.str;
      if (it.hasEOL) out += "\n";
      lastY = y;
    }
    return out;
  }

  async function extract(bytes, progress) {
    if (!pdfjs) {
      pdfjs = await import(PDFJS);
      pdfjs.GlobalWorkerOptions.workerSrc = PDFJS_WORKER;
    }
    const doc = await pdfjs.getDocument({ data: bytes }).promise;
    const pages = [];
    let chars = 0;
    for (let n = 1; n <= doc.numPages; n++) {
      const page = await doc.getPage(n);
      const text = pageText(await page.getTextContent());
      chars += text.trim().length;
      pages.push({ page: n, text });
      page.cleanup();
      if (n % 50 === 0 || n === doc.numPages) progress(`Read ${n} of ${doc.numPages} pages`);
    }
    await doc.destroy();
    if (chars < 40 * Math.min(doc.numPages, 5)) {
      throw new Error("This PDF has no text layer (it is probably scanned), and pcb-live has no OCR.");
    }
    return pages;
  }

  // Read a dropped PDF. `bytes` may be a view into the wasm's memory, so
  // it is copied before anything waits.
  function read(request_id, key, name, bytes) {
    const copy = bytes.slice();
    (async () => {
      try {
        send("Progress", { request_id, text: `Reading ${name}…` });
        const pages = await extract(copy, (text) => send("Progress", { request_id, text }));
        try {
          await put(key, { key, name, pages, index: null });
        } catch (e) {
          console.warn("pcb-live: the datasheet could not be kept in browser storage", e);
        }
        send("Pages", { request_id, key, name, pages, index: null });
      } catch (e) {
        send("Error", { request_id, message: String((e && e.message) || e) });
      }
    })();
  }

  // The datasheet kept for `key`, if any.
  function lookup(request_id, key) {
    (async () => {
      try {
        const v = await get(key);
        if (v) send("Pages", { request_id, key: v.key, name: v.name, pages: v.pages, index: v.index ?? null });
        else send("Missing", { request_id, key });
      } catch (e) {
        send("Missing", { request_id, key });
      }
    })();
  }

  // Keep the meaning index (the viewer's JSON) beside the pages.
  function saveIndex(key, json) {
    (async () => {
      try {
        const v = await get(key);
        if (v) await put(key, { ...v, index: JSON.parse(json) });
      } catch (e) {
        console.warn("pcb-live: the datasheet index could not be kept", e);
      }
    })();
  }

  // Download text as a file (the sidecar export).
  function download(name, text) {
    const url = URL.createObjectURL(new Blob([text], { type: "application/json" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = name;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  function listen(f) {
    listener = f;
  }

  globalThis.pcbDatasheet = { read, lookup, saveIndex, download, listen };
})();
