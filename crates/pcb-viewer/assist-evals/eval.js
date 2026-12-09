// The eval page (SPEC 14.10): runs each model over cases.json as the
// viewer would (the template's buttons, then Write) and posts the raw
// replies to run.mjs, which saves them for `assist-evals score`. With
// `?decide=model` the model picks the buttons first (Decide), to measure
// whether a model chooses well enough to be given the choice (14.1).
//
// Scoring is not done here: the Rust scorer checks each decision again,
// as the viewer does.

import * as webllm from "https://esm.run/@mlc-ai/web-llm@0.2";

const params = new URLSearchParams(location.search);
const limit = Number(params.get("limit") || 0);
const only = params.get("only") || "";
// Skip the cases a model's results file already holds (after a crash, say).
const resume = params.has("resume");
const slug = (s) => s.replace(/[^A-Za-z0-9.-]/g, "_");
const modelDecides = params.get("decide") === "model";

// WebLLM sometimes frees its JSON grammar object and the engine stops
// working ("already deleted", "disposed"); reloading the model fixes it.
const broken = (e) => /deleted|disposed/i.test(String(e));

function log(text) {
  document.body.textContent += text + "\n";
  fetch("/log", { method: "POST", body: text }).catch(() => {});
}

// Must match pcb_core::assistant::buttons_text.
function buttonsText(labels) {
  if (!labels.length) return "There are no buttons to describe.";
  return "Then one sentence for each of these buttons, saying why it helps:\n" + labels.map((l) => "- " + l).join("\n");
}

// As pcb_core::assistant::read_decision: known IDs, no repeats, at most max.
function readDecision(json, choices, max) {
  try {
    const ids = JSON.parse(json.trim()).ids;
    if (!Array.isArray(ids)) return null;
    const out = [];
    for (const id of ids) {
      if (typeof id === "string" && choices.some((c) => c.id === id) && !out.includes(id)) out.push(id);
    }
    return out.slice(0, Math.min(max, 3));
  } catch {
    return null;
  }
}

// As the viewer's shim: reasoning models (DeepSeek R1, Qwen 3 and 3.5)
// run with thinking off, and a <think> block that still comes through is
// left out.
let currentModel = "";
const THINKS = /DeepSeek-R1|Qwen3/i;
function noThinking() {
  return THINKS.test(currentModel) ? { extra_body: { enable_thinking: false } } : {};
}
function withoutThink(text) {
  return text.replace(/<think>[\s\S]*?(<\/think>|$)/g, "").replace(/^\s*<\/think>/, "").trim();
}

// As the viewer's shim: the schema first; when the engine's grammar
// fails (seen with Qwen 2.5 3B), no format. The scorer checks every decision against the menu anyway.
async function decide(engine, messages, schema, max_tokens = 64) {
  const formats = [
    ["schema", { type: "json_object", schema: JSON.stringify(schema) }],
    // Plain JSON mode fails in the same engines, so straight to no format.
    ["free", undefined],
  ];
  let last;
  for (const [mode, response_format] of formats) {
    try {
      const d = await engine.chat.completions.create({ messages, temperature: 0, max_tokens, ...(response_format ? { response_format } : {}), ...noThinking() });
      return { json: withoutThink(d.choices?.[0]?.message?.content ?? ""), mode };
    } catch (e) {
      last = e;
      if (!/grammar/i.test(String(e))) throw e;
    }
  }
  throw last;
}

async function runCase(engine, c) {
  const r = { id: c.id, decision: "", text: "", decide_ms: 0, write_ms: 0, tokens: 0 };
  try {
    let t = performance.now();
    if (modelDecides) {
      const d = await decide(engine, c.decide, c.schema);
      r.decision = d.json;
      r.decide_mode = d.mode;
    } else {
      r.decision = JSON.stringify({ ids: c.template.action_ids });
      r.decide_mode = "code";
    }
    r.decide_ms = performance.now() - t;
    // As the viewer: an unreadable or empty pick writes about the
    // template's buttons (the scorer still scores the pick itself).
    let ids = readDecision(r.decision, c.choices, c.max);
    if (!ids || !ids.length) ids = c.template.action_ids;
    const labels = ids.map((id) => c.choices.find((x) => x.id === id)?.label).filter(Boolean);
    const messages = c.write.map((m) => ({ ...m, content: m.content.replace("{{buttons}}", buttonsText(labels)) }));
    t = performance.now();
    const chunks = await engine.chat.completions.create({ messages, temperature: 0.2, max_tokens: 400, stream: true, ...noThinking() });
    for await (const ch of chunks) {
      const text = ch.choices?.[0]?.delta?.content;
      if (text) {
        r.text += text;
        r.tokens += 1;
      }
    }
    r.text = withoutThink(r.text);
    r.write_ms = performance.now() - t;
  } catch (e) {
    r.error = String((e && e.message) || e);
  }
  return r;
}

// An Ask the board question (SPEC 14.8): the plan step only. Code runs
// the queries and the scorer checks the plan, so no answer is written.
async function runQuestion(engine, q, small) {
  const r = { id: q.id, decision: "", text: "", decide_ms: 0, write_ms: 0, tokens: 0 };
  try {
    const t = performance.now();
    const d = small
      ? await decide(engine, q.intent, q.intent_schema, 64)
      : await decide(engine, q.planned, q.planned_schema, 48 * 4);
    r.decision = d.json;
    r.decide_mode = d.mode;
    r.decide_ms = performance.now() - t;
  } catch (e) {
    r.error = String((e && e.message) || e);
  }
  return r;
}

// One sentence of a drafting case (SPEC 14.8a): the model's rules for it.
// The scorer reads them as the viewer does.
async function runDraft(engine, id, messages, schema) {
  const r = { id, decision: "", text: "", decide_ms: 0, write_ms: 0, tokens: 0 };
  try {
    const t = performance.now();
    // As the viewer's shim: 48 tokens per rule, two rules a sentence.
    const out = await decide(engine, messages, schema, 48 * 2);
    r.decision = out.json;
    r.decide_mode = out.mode;
    r.decide_ms = performance.now() - t;
  } catch (e) {
    r.error = String((e && e.message) || e);
  }
  return r;
}

// One placement goal (SPEC 14.9): the kind of spot the model reads in it.
// The scorer ranks the part's candidates by that, as the viewer does.
async function runPlace(engine, p) {
  const r = { id: p.id, decision: "", text: "", decide_ms: 0, write_ms: 0, tokens: 0 };
  try {
    const t = performance.now();
    const out = await decide(engine, p.messages, p.schema);
    r.decision = out.json;
    r.decide_mode = out.mode;
    r.decide_ms = performance.now() - t;
  } catch (e) {
    r.error = String((e && e.message) || e);
  }
  return r;
}

// `?extract`: read each drafting case's PDF with the viewer's own reader
// (datasheet.js and pdf.js) and save its pages for `assist-evals build`.
async function extract() {
  await new Promise((resolve, reject) => {
    const s = document.createElement("script");
    s.src = "/web/datasheet.js";
    s.onload = resolve;
    s.onerror = () => reject(new Error("no datasheet.js"));
    document.head.appendChild(s);
  });
  const waiting = new Map();
  globalThis.pcbDatasheet.listen((text) => {
    const m = JSON.parse(text);
    const w = waiting.get(m.payload.request_id);
    if (!w) return;
    if (m.type === "Progress") log(`   ${m.payload.text}`);
    else if (m.type === "Pages") w.resolve(m.payload.pages);
    else if (m.type === "Error") w.reject(new Error(m.payload.message));
  });
  const specs = await (await fetch("drafting.json")).json();
  let id = 0;
  for (const spec of specs) {
    log(`== ${spec.file}`);
    const res = await fetch(`datasheets/${spec.file}`);
    if (!res.ok) {
      log(`ERROR datasheets/${spec.file} is missing`);
      continue;
    }
    const bytes = new Uint8Array(await res.arrayBuffer());
    const n = ++id;
    const pages = await new Promise((resolve, reject) => {
      waiting.set(n, { resolve, reject });
      globalThis.pcbDatasheet.read(n, spec.file, spec.file, bytes);
    });
    await fetch(`/pages?file=${encodeURIComponent(spec.file)}`, { method: "POST", body: JSON.stringify(pages) });
    log(`   ${pages.length} pages saved`);
  }
  await fetch("/done", { method: "POST", body: "ok" });
}

// `?delete=ID`: remove one model from this browser's cache, and stop.
async function deleteModel(id) {
  await webllm.deleteModelAllInfoInCache(id);
  const left = await webllm.hasModelInCache(id);
  log(left ? `ERROR ${id} is still in the cache` : `deleted ${id} from the cache`);
  await fetch("/done", { method: "POST", body: left ? "error" : "ok" });
}

async function main() {
  if (params.get("delete")) return deleteModel(params.get("delete"));
  if (params.has("extract")) return extract();
  if (!("gpu" in navigator) || !(await navigator.gpu.requestAdapter())) {
    log("ERROR no WebGPU adapter in this browser");
    await fetch("/done", { method: "POST", body: "no webgpu" });
    return;
  }
  const suite = await (await fetch("cases.json")).json();
  const models = (params.get("models") || suite.models.join(",")).split(",").filter(Boolean);
  const picked = (c) => !only || only.split(",").some((p) => c.id.startsWith(p));
  let cases = suite.cases.filter(picked);
  let questions = (suite.questions || []).filter(picked);
  let drafts = (suite.drafts || []).filter(picked);
  let places = (suite.places || []).filter(picked);
  if (limit) {
    cases = cases.slice(0, limit);
    questions = questions.slice(0, limit);
    drafts = drafts.slice(0, limit);
    places = places.slice(0, limit);
  }
  log(`${cases.length} cases, ${questions.length} questions, ${drafts.length} datasheets, ${places.length} placement goals, models: ${models.join(", ")}`);
  for (const model of models) {
    currentModel = model;
    log(`== ${model}: loading`);
    let engine;
    const t = performance.now();
    let last = -1;
    const progress = (p) => {
      const pc = Math.floor((p.progress ?? 0) * 10);
      if (pc !== last) {
        last = pc;
        log(`   ${p.text}`);
      }
    };
    // Downloads drop now and then; the cache keeps what was fetched.
    for (let attempt = 1; !engine && attempt <= 4; attempt++) {
      try {
        engine = await webllm.CreateMLCEngine(model, { initProgressCallback: progress });
      } catch (e) {
        log(`   load attempt ${attempt} failed: ${e}`);
      }
    }
    if (!engine) {
      log(`ERROR ${model} failed to load`);
      continue;
    }
    const load_ms = performance.now() - t;
    log(`   loaded in ${(load_ms / 1000).toFixed(1)} s`);
    let done = new Set();
    if (resume) {
      const saved = await fetch(`results/${slug(model)}.json`);
      if (saved.ok) done = new Set((await saved.json()).replies.map((r) => r.id));
      log(`   resuming: ${done.size} cases already saved`);
    }
    // Each reply is saved as it comes (the server merges by case), so a
    // GPU reset part way through keeps what was done; --resume carries on.
    const save = (replies) =>
      fetch("/result", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model, load_ms, replies }) });
    for (const [i, c] of cases.entries()) {
      if (done.has(c.id)) continue;
      let r = await runCase(engine, c);
      if (r.error && broken(r.error)) {
        // A reload doesn't clear it: start a fresh engine (from the cache).
        log(`   the engine broke (${r.error}); starting a fresh one and trying again`);
        try {
          await engine.unload();
        } catch {}
        engine = await webllm.CreateMLCEngine(model);
        r = await runCase(engine, c);
      }
      await save([r]);
      log(`   ${i + 1}/${cases.length} ${c.id} ${r.error ? "ERROR " + r.error : `${r.decision} ${((r.decide_ms + r.write_ms) / 1000).toFixed(1)} s`}`);
    }
    const small = (suite.small_models || []).includes(model);
    for (const [i, q] of questions.entries()) {
      if (done.has(q.id)) continue;
      let r = await runQuestion(engine, q, small);
      if (r.error && broken(r.error)) {
        log(`   the engine broke (${r.error}); starting a fresh one and trying again`);
        try {
          await engine.unload();
        } catch {}
        engine = await webllm.CreateMLCEngine(model);
        r = await runQuestion(engine, q, small);
      }
      await save([r]);
      log(`   q ${i + 1}/${questions.length} ${q.id} ${r.error ? "ERROR " + r.error : `${r.decision} ${(r.decide_ms / 1000).toFixed(1)} s`}`);
    }
    for (const d of drafts) {
      for (const [k, messages] of d.calls.entries()) {
        const id = `${d.id}#${d.sentences[k].n}`;
        if (done.has(id)) continue;
        let r = await runDraft(engine, id, messages, d.schema);
        if (r.error && broken(r.error)) {
          log(`   the engine broke (${r.error}); starting a fresh one and trying again`);
          try {
            await engine.unload();
          } catch {}
          engine = await webllm.CreateMLCEngine(model);
          r = await runDraft(engine, id, messages, d.schema);
        }
        await save([r]);
        log(`   ${id} ${r.error ? "ERROR " + r.error : `${r.decision} ${(r.decide_ms / 1000).toFixed(1)} s`}`);
      }
    }
    for (const [i, p] of places.entries()) {
      // An empty goal is ranked by score; the viewer doesn't ask the model.
      if (done.has(p.id) || !p.goal.trim()) continue;
      let r = await runPlace(engine, p);
      if (r.error && broken(r.error)) {
        log(`   the engine broke (${r.error}); starting a fresh one and trying again`);
        try {
          await engine.unload();
        } catch {}
        engine = await webllm.CreateMLCEngine(model);
        r = await runPlace(engine, p);
      }
      await save([r]);
      log(`   place ${i + 1}/${places.length} ${p.id} ${r.error ? "ERROR " + r.error : `${r.decision} ${(r.decide_ms / 1000).toFixed(1)} s`}`);
    }
    await engine.unload();
  }
  await fetch("/done", { method: "POST", body: "ok" });
}

main().catch(async (e) => {
  log("ERROR " + e);
  await fetch("/done", { method: "POST", body: "error" });
});
