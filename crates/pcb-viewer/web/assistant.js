// The assistant shim (SPEC 14.1). pcb-viewer's wasm posts JSON
// `ModelRequest`s here and listens for JSON `ModelResponse`s; this file
// turns them into WebLLM calls on an engine that runs in its own Web
// Worker (assistant-worker.js), started on the first Load.
//
// Requests run one at a time, in order; Cancel stops the running one or
// drops a queued one. Nothing here sees the board: only the messages the
// viewer built from facts packets.
(function () {
  "use strict";

  // Pinned to a minor version, so a WebLLM release cannot change the API
  // under us. The worker imports the same version.
  const WEBLLM = "https://esm.run/@mlc-ai/web-llm@0.2";

  let listener = null;
  let webllm = null;
  let engine = null;
  let engineWorker = null;
  let loadedId = null;
  const queue = [];
  let running = null; // { request_id }
  let busy = false;

  function send(type, payload) {
    const text = JSON.stringify({ type, payload });
    if (listener) listener(text);
  }

  function fail(request_id, e) {
    send("Error", { request_id: request_id ?? null, message: String((e && e.message) || e) });
  }

  async function webgpu() {
    if (!("gpu" in navigator)) return "this browser has no WebGPU";
    try {
      const adapter = await navigator.gpu.requestAdapter();
      return adapter ? null : "no WebGPU adapter was found";
    } catch (e) {
      return "WebGPU failed: " + e;
    }
  }

  // Downloads drop now and then; the cache keeps the shards fetched so
  // far, so a retry picks up where it stopped.
  const LOAD_ATTEMPTS = 4;

  async function load(model_id) {
    for (let attempt = 1; ; attempt++) {
      try {
        return await loadOnce(model_id);
      } catch (e) {
        const network = String(e).includes("fetch");
        if (!network || attempt >= LOAD_ATTEMPTS) throw e;
        send("LoadProgress", { progress: 0, text: `The download stopped (${e}); trying again (${attempt + 1}/${LOAD_ATTEMPTS})` });
      }
    }
  }

  async function loadOnce(model_id) {
    const why = await webgpu();
    if (why) {
      send("Unavailable", { reason: why });
      return;
    }
    const started = performance.now();
    const progress = (r) => send("LoadProgress", { progress: r.progress ?? 0, text: r.text ?? "" });
    if (!webllm) webllm = await import(WEBLLM);
    if (!engine) {
      const worker = new Worker(new URL("./assistant-worker.js", document.baseURI), { type: "module" });
      try {
        engine = await webllm.CreateWebWorkerMLCEngine(worker, model_id, { initProgressCallback: progress });
        engineWorker = worker;
      } catch (e) {
        // A failed download (often a dropped connection) is retried with a
        // fresh worker; the shards fetched so far stay in the cache.
        worker.terminate();
        throw e;
      }
    } else if (loadedId !== model_id) {
      engine.setInitProgressCallback(progress);
      await engine.reload(model_id);
    }
    loadedId = model_id;
    send("Loaded", { model_id, load_ms: performance.now() - started });
  }

  function needEngine() {
    if (!engine || !loadedId) throw new Error("no model is loaded");
  }

  // Reasoning models (DeepSeek R1, Qwen 3 and 3.5) think in a <think>
  // block before answering. Thinking is turned off for them (WebLLM fills
  // in an empty block) so the token budgets go to the answer, and any
  // block that still comes through is left out of what the viewer gets.
  const THINKS = /DeepSeek-R1|Qwen3/i;
  function noThinking() {
    return THINKS.test(loadedId || "") ? { extra_body: { enable_thinking: false } } : {};
  }
  function withoutThink(text) {
    return text.replace(/<think>[\s\S]*?(<\/think>|$)/g, "").replace(/^\s*<\/think>/, "").trim();
  }
  // A filter for streamed text: drops <think> … </think>, holding back a
  // chunk's tail that could be the start of a tag.
  function thinkFilter() {
    let held = "";
    let inside = false;
    let started = false;
    return (chunk, end) => {
      held += chunk;
      let out = "";
      for (;;) {
        if (inside) {
          const i = held.indexOf("</think>");
          if (i < 0) {
            held = end ? "" : held.slice(-7);
            return out;
          }
          held = held.slice(i + 8);
          inside = false;
        } else {
          const i = held.indexOf("<think>");
          if (i >= 0) {
            out += held.slice(0, i);
            held = held.slice(i + 7);
            inside = true;
            continue;
          }
          // A stray closing tag (the empty block WebLLM filled in).
          held = held.replace("</think>", "");
          const keep = end ? 0 : Math.min(7, held.length);
          let cut = held.length;
          for (let k = keep; k > 0; k--) {
            if ("<think>".startsWith(held.slice(-k)) || "</think>".startsWith(held.slice(-k))) {
              cut = held.length - k;
              break;
            }
          }
          out += held.slice(0, cut);
          held = held.slice(cut);
          if (!started) {
            out = out.replace(/^\s+/, "");
            if (out) started = true;
          }
          return out;
        }
      }
    };
  }

  async function decide(p) {
    needEngine();
    // The schema first. With some models the engine's grammar rejects
    // the model's own tokens ("rejected the newly sampled token"), and
    // plain JSON mode fails the same way; then no format. The viewer checks every decision
    // against the menu (read_decision), so a button can't be made up.
    const formats = [{ type: "json_object", schema: JSON.stringify(p.schema) }, undefined];
    let reply;
    for (const [i, response_format] of formats.entries()) {
      try {
        reply = await engine.chat.completions.create({
          messages: p.messages,
          temperature: 0,
          max_tokens: Math.max(64, 48 * (p.max || 1)),
          ...(response_format ? { response_format } : {}),
          ...noThinking(),
        });
        break;
      } catch (e) {
        if (!/grammar/i.test(String(e)) || i === formats.length - 1) throw e;
      }
    }
    const json = withoutThink(reply.choices?.[0]?.message?.content ?? "");
    send("Decision", { request_id: p.request_id, json, probabilities: null });
  }

  async function write(p) {
    needEngine();
    const chunks = await engine.chat.completions.create({
      messages: p.messages,
      temperature: 0.2,
      max_tokens: 400,
      stream: true,
      ...noThinking(),
    });
    const filter = thinkFilter();
    for await (const c of chunks) {
      const text = filter(c.choices?.[0]?.delta?.content || "", false);
      if (text) send("Token", { request_id: p.request_id, text });
    }
    const rest = filter("", true);
    if (rest) send("Token", { request_id: p.request_id, text: rest });
    send("Done", { request_id: p.request_id });
  }

  // Embeddings (14.8a) run in their own worker with Transformers.js; they
  // need no WebGPU and no chat model.
  let embedWorker = null;
  let embedSeq = 0;
  const embedWaiting = new Map();

  function embed(p) {
    if (!embedWorker) {
      embedWorker = new Worker(new URL("./embed-worker.js", document.baseURI), { type: "module" });
      embedWorker.onmessage = (e) => {
        const w = embedWaiting.get(e.data.id);
        embedWaiting.delete(e.data.id);
        if (w) e.data.error ? w.reject(new Error(e.data.error)) : w.resolve(e.data.vectors);
      };
      embedWorker.onerror = (e) => {
        for (const w of embedWaiting.values()) w.reject(new Error(e.message || "the embedding worker failed"));
        embedWaiting.clear();
        embedWorker = null;
      };
    }
    const id = ++embedSeq;
    return new Promise((resolve, reject) => {
      embedWaiting.set(id, { resolve, reject });
      embedWorker.postMessage({ id, texts: p.texts });
    }).then((vectors) => send("Embedded", { request_id: p.request_id, vectors }));
  }

  // WebLLM sometimes frees its JSON grammar object, and the engine then
  // fails every request ("already deleted", "disposed"); a reload doesn't
  // clear it. A fresh engine in a fresh worker (the model comes from the
  // cache) does; the request is tried once more.
  async function recovering(f) {
    try {
      await f();
    } catch (e) {
      if (!/deleted|disposed/i.test(String(e)) || !engine || !loadedId) throw e;
      const id = loadedId;
      engineWorker?.terminate();
      engine = null;
      engineWorker = null;
      loadedId = null;
      await loadOnce(id);
      await f();
    }
  }

  async function run(req) {
    const p = req.payload || {};
    running = { request_id: p.request_id };
    try {
      switch (req.type) {
        case "Load":
          await load(p.model_id);
          break;
        case "Decide":
          await recovering(() => decide(p));
          break;
        case "Write":
          // Not retried: its tokens may already be on screen.
          await write(p);
          break;
        case "Embed":
          await embed(p);
          break;
        default:
          fail(p.request_id, "unknown request " + req.type);
      }
    } catch (e) {
      fail(p.request_id, e);
    } finally {
      running = null;
    }
  }

  async function pumpQueue() {
    if (busy) return;
    busy = true;
    while (queue.length) await run(queue.shift());
    busy = false;
  }

  function post(text) {
    const req = JSON.parse(text);
    if (req.type === "Cancel") {
      const id = req.payload.request_id;
      const i = queue.findIndex((q) => q.payload && q.payload.request_id === id);
      if (i >= 0) queue.splice(i, 1);
      else if (running && running.request_id === id && engine) engine.interruptGenerate();
      return;
    }
    queue.push(req);
    pumpQueue();
  }

  function listen(f) {
    listener = f;
  }

  globalThis.pcbAssistant = { post, listen };
})();
