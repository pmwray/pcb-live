// The eval page (SPEC 14.10): runs each model over cases.json as the
// viewer would (Decide, then Write with the chosen buttons) and posts the
// raw replies to run.mjs, which saves them for `assist-evals score`.
//
// Scoring is not done here: the Rust scorer checks each decision again,
// as the viewer does.

import * as webllm from "https://esm.run/@mlc-ai/web-llm@0.2";

const params = new URLSearchParams(location.search);
const limit = Number(params.get("limit") || 0);
const only = params.get("only") || "";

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

// As the viewer's shim: the schema first; when the engine's grammar
// fails (seen with Qwen 2.5 3B), no format. The scorer checks every decision against the menu anyway.
async function decide(engine, messages, schema) {
  const formats = [
    ["schema", { type: "json_object", schema: JSON.stringify(schema) }],
    // Plain JSON mode fails in the same engines, so straight to no format.
    ["free", undefined],
  ];
  let last;
  for (const [mode, response_format] of formats) {
    try {
      const d = await engine.chat.completions.create({ messages, temperature: 0, max_tokens: 64, ...(response_format ? { response_format } : {}) });
      return { json: d.choices?.[0]?.message?.content ?? "", mode };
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
    const d = await decide(engine, c.decide, c.schema);
    r.decision = d.json;
    r.decide_mode = d.mode;
    r.decide_ms = performance.now() - t;
    // As the viewer: an unreadable or empty pick writes about the
    // template's buttons (the scorer still scores the pick itself).
    let ids = readDecision(r.decision, c.choices, c.max);
    if (!ids || !ids.length) ids = c.template.action_ids;
    const labels = ids.map((id) => c.choices.find((x) => x.id === id)?.label).filter(Boolean);
    const messages = c.write.map((m) => ({ ...m, content: m.content.replace("{{buttons}}", buttonsText(labels)) }));
    t = performance.now();
    const chunks = await engine.chat.completions.create({ messages, temperature: 0.2, max_tokens: 400, stream: true });
    for await (const ch of chunks) {
      const text = ch.choices?.[0]?.delta?.content;
      if (text) {
        r.text += text;
        r.tokens += 1;
      }
    }
    r.text = r.text.trim();
    r.write_ms = performance.now() - t;
  } catch (e) {
    r.error = String((e && e.message) || e);
  }
  return r;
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
  if (!("gpu" in navigator) || !(await navigator.gpu.requestAdapter())) {
    log("ERROR no WebGPU adapter in this browser");
    await fetch("/done", { method: "POST", body: "no webgpu" });
    return;
  }
  const suite = await (await fetch("cases.json")).json();
  const models = (params.get("models") || suite.models.join(",")).split(",").filter(Boolean);
  let cases = suite.cases.filter((c) => !only || only.split(",").some((p) => c.id.startsWith(p)));
  if (limit) cases = cases.slice(0, limit);
  log(`${cases.length} cases, models: ${models.join(", ")}`);
  for (const model of models) {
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
    const replies = [];
    for (const [i, c] of cases.entries()) {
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
      replies.push(r);
      log(`   ${i + 1}/${cases.length} ${c.id} ${r.error ? "ERROR " + r.error : `${r.decision} ${((r.decide_ms + r.write_ms) / 1000).toFixed(1)} s`}`);
    }
    await fetch("/result", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model, load_ms, replies }) });
    await engine.unload();
  }
  await fetch("/done", { method: "POST", body: "ok" });
}

main().catch(async (e) => {
  log("ERROR " + e);
  await fetch("/done", { method: "POST", body: "error" });
});
