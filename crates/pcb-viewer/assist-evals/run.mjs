#!/usr/bin/env node
// Runs the assistant eval suite in a real browser (SPEC 14.10). No npm
// packages: it serves this folder, opens eval.html in Chrome or Edge with
// WebGPU on, and saves what the page posts back.
//
//   cargo run --release -p pcb-bridge --bin assist-evals -- build
//   node crates/pcb-viewer/assist-evals/run.mjs --extract   (once: datasheet text for the drafting cases)
//   node crates/pcb-viewer/assist-evals/run.mjs [--models ID,ID] [--only PREFIX,..] [--limit N] [--resume] [--decide-model] [--headed] [--browser PATH]
//   cargo run --release -p pcb-bridge --bin assist-evals -- score
//
// `--delete MODEL` removes one model from the runner's cache instead.
//
// Models are downloaded on first use into `.browser/` beside this file
// (ignored by git), so later runs start fast.

import { createServer } from "node:http";
import { spawn } from "node:child_process";
import { readFile, writeFile, mkdir } from "node:fs/promises";
import { existsSync } from "node:fs";
import { basename, dirname, join, extname, normalize } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const opt = (name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
};

const BROWSERS = [
  process.env.EVAL_BROWSER,
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "C:/Program Files/Microsoft/Edge/Application/msedge.exe",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
].filter(Boolean);
const browser = opt("--browser") ?? BROWSERS.find((p) => existsSync(p));
if (!browser) {
  console.error("No Chrome or Edge found: pass --browser PATH");
  process.exit(2);
}
if (!existsSync(join(here, "cases.json"))) {
  console.error("No cases.json: run `cargo run --release -p pcb-bridge --bin assist-evals -- build` first");
  process.exit(2);
}

const TYPES = { ".html": "text/html", ".js": "text/javascript", ".mjs": "text/javascript", ".json": "application/json", ".pdf": "application/pdf" };
const slug = (s) => s.replace(/[^A-Za-z0-9.-]/g, "_");
let child;
let finished;
const done = new Promise((r) => (finished = r));

const body = (req) =>
  new Promise((resolve) => {
    const parts = [];
    req.on("data", (c) => parts.push(c));
    req.on("end", () => resolve(Buffer.concat(parts).toString("utf8")));
  });

const server = createServer(async (req, res) => {
  const url = new URL(req.url, "http://localhost");
  try {
    if (req.method === "POST" && url.pathname === "/log") {
      console.log(await body(req));
    } else if (req.method === "POST" && url.pathname === "/result") {
      const text = await body(req);
      const run = JSON.parse(text);
      await mkdir(join(here, "results"), { recursive: true });
      const file = join(here, "results", slug(run.model) + ".json");
      // A partial run (--only, --limit) updates the cases it ran.
      if (existsSync(file)) {
        const old = JSON.parse(await readFile(file, "utf8"));
        const ran = new Set(run.replies.map((r) => r.id));
        run.replies = [...old.replies.filter((r) => !ran.has(r.id)), ...run.replies];
        run.load_ms ??= old.load_ms;
      }
      await writeFile(file, JSON.stringify(run, null, 2));
      console.log(`saved ${file}`);
    } else if (req.method === "POST" && url.pathname === "/pages") {
      // --extract: a datasheet's pages, as pdf.js read them in the page.
      const file = basename(url.searchParams.get("file") || "");
      if (!file.endsWith(".pdf")) throw new Error("not a datasheet");
      const out = join(here, "datasheets", file + ".pages.json");
      await writeFile(out, await body(req));
      console.log(`saved ${out}`);
    } else if (req.method === "POST" && url.pathname === "/done") {
      finished(await body(req));
    } else {
      // The viewer's own datasheet reader, so the evals read PDFs as it does.
      const web = url.pathname.startsWith("/web/") ? join(here, "..", "web", basename(url.pathname)) : null;
      const path = web ?? normalize(join(here, url.pathname === "/" ? "eval.html" : url.pathname));
      if ((!web && !path.startsWith(here)) || path.includes(".browser")) throw new Error("not served");
      res.setHeader("content-type", TYPES[extname(path)] ?? "application/octet-stream");
      res.end(await readFile(path));
      return;
    }
    res.end("ok");
  } catch (e) {
    res.statusCode = 404;
    res.end(String(e));
  }
});

server.listen(Number(opt("--port") ?? 8093), "127.0.0.1", () => {
  const { port } = server.address();
  const q = new URLSearchParams();
  if (opt("--models")) q.set("models", opt("--models"));
  if (opt("--limit")) q.set("limit", opt("--limit"));
  if (opt("--only")) q.set("only", opt("--only"));
  if (opt("--delete")) q.set("delete", opt("--delete"));
  if (args.includes("--resume")) q.set("resume", "1");
  if (args.includes("--extract")) q.set("extract", "1");
  if (args.includes("--decide-model")) q.set("decide", "model");
  const page = `http://127.0.0.1:${port}/eval.html?${q}`;
  const flags = [
    `--user-data-dir=${join(here, ".browser")}`,
    "--no-first-run",
    "--no-default-browser-check",
    "--enable-unsafe-webgpu",
    "--enable-features=Vulkan",
    ...(args.includes("--headed") ? [] : ["--headless=new"]),
    page,
  ];
  console.log(`${browser}\n${page}`);
  child = spawn(browser, flags, { stdio: "ignore" });
  child.on("exit", (code) => finished(`the browser exited (${code})`));
});

const how = await done;
console.log(`finished: ${how}`);
child?.kill();
server.close();
process.exit(how === "ok" ? 0 : 1);
