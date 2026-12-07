# pcb-live: WebLLM assistant in the web viewer (design)

pcb-live's web viewer gains an **assistant**: a WebLLM model running in its own Web Worker in the browser tab, which reads facts that pcb-live's code computes and explains, answers and proposes. It never changes the board itself.

There are six features:
- **Explain a DRC marker**
- **Why won't this route**
- **Review this part**
- **Ask the board**: read-only query tools
- **Placement proposals**: code-generated candidates, ranked by the model
- **Part requirement tables**: drafted from PDF datasheets and checked by code

Answers can offer **action buttons**, chosen from a menu that code builds. Buttons that only look at things run at once; buttons that change the board preview first. On a KiCad-linked bridge, no button makes batch changes.

The model downloads on first use, after asking. Users choose it from a short list that shows each model's per-feature eval scores, and **Test on this device** measures speed on their own machine. Without WebGPU, the first three features fall back to fixed-text templates.

Decision steps and datasheet reading sit behind one backend interface. The browser is the only backend in Section 14. A later, separate Cloudflare Workers AI integration adds a cloud backend.

The work is built in four waves, each with its own acceptance gate. This doc becomes SPEC Section 14.

## Terms

- **assistant**: the WebLLM model running in the web viewer's browser tab, plus the panels that show its answers. *Avoid:* AI, copilot, agent.
- **facts packet**: the structured JSON that pcb-live's code builds for one request (a DRC marker, an airwire, a part). It is the only board knowledge the model receives. *Avoid:* context dump, board export.
- **action button**: a button under an assistant answer that runs an existing pcb-live command (route a connection, select a part, accept a suggestion). Code builds it, and the model can only choose among the buttons code offers. *Avoid:* tool call, auto-fix.
- **eval suite**: a fixed set of facts packets and questions with known good answers, scored automatically by code, used to compare models feature by feature. *Avoid:* benchmark score, leaderboard.
- **decision step**: a point where the assistant must choose from a fixed list that code provides (a query type, an action button, a ranking of candidates), as opposed to writing text. *Avoid:* tool call, routing.

## Why

The user asked for "a lightweight llm that we can run in the browser that can aid placement, routing and explain DRC errors". They then asked about using it for "spotting missing decoupling caps", and settled that it should only be used in the web viewer.

Two experiences on the A500-ARClone board on 2026-12-06 and 2026-12-07 shaped the principle that **code computes facts and makes every change; the model reads, explains and proposes**:
- konnect's decoupling audit reported 23 missing caps, of which 20 were false. A distance check in code found the 3 real ones. A model explaining the audit would have explained 20 false errors convincingly.
- A batch reroute of 13 nets, including power nets, reworked 49 nets in KiCad in one step and had to be reverted.
- The last 16 airwires failed with only "no route". An explanation of what blocks each end would have saved the investigation.

## Locked decisions

### Q1. Which features go into Section 14's first version

**All six: Explain a DRC marker, Why won't this route, Review this part, Ask the board, Placement proposals, Part requirement tables.**

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| **A. Explain a DRC marker** | **good** | **good** | **good** | **good** |
| **B. Why won't this route** | **good** | **mixed** | **good** | **mixed** |
| **C. Review this part** | **good** | **good** | **good** | **mixed** |
| **D. Ask the board** | **good** | **mixed** | **mixed** | **mixed** |
| **E. Placement proposals** | **mixed** | **poor** | **mixed** | **poor** |
| **F. Part requirement tables** | **mixed** | **good** | **good** | **good** |

The recommendation was A, B and C only, with D, E and F listed as later work. The user chose all six.

What each feature needs:
- **A:** a facts packet for the marker: both items, their nets, the layer and the neighbours.
- **B:** new router code that finds what boxes in each end of an airwire.
- **C:** a part's decoupling (Section 13), unrouted nets, overlaps and pin-swap options (12.3).
- **D:** multi-step tool calling, the weakest skill of small browser models. Q4, Q12 and Q13 constrain it to keep that manageable.
- **E:** the original form asked the model for geometry, its weakest skill. Q5 moves the geometry into code.
- **F:** mostly code. Q6 and Q15 make the model's part the reading and drafting.

Rejected: none. The order is set by Q21.

### Q2. How the assistant's answers turn into changes on the board

**B: action buttons from a menu code offers.**

With each facts packet, code lists the commands that make sense, such as route this connection, select U203, or rip up and reroute PORT6. The model picks and explains up to three. Each becomes an action button, which runs the command as a normal viewer action, with its checks and an undo entry.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. Text only | mixed | good | good | good |
| **B. Action buttons from a code-built menu** | **good** | **good** | **good** | **good** |
| C. Model calls pcb-live's commands itself, user approves each | mixed | mixed | poor | mixed |

B is best or tied on every axis. A model that is wrong can only recommend an unhelpful button, never an invalid command, because it chooses by ID. The cost is that code must build a sensible menu for each feature.

Rejected:
- **A** leaves every action to the user, so a clear fix still takes several manual steps.
- **C** gives a small model free-form arguments (coordinates, net names) that it will sometimes get wrong, and approving every step becomes tiring.

### Q4. How Ask the board gets its answers

**A: typed read-only query tools.**

The tool groups are set in Q12, about a dozen tools in all. The model calls up to four per question. Code checks each call's arguments against the board (for example, that a net name exists) and returns a clear error rather than guessing.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| **A. Read-only query tools, up to four calls, validated by code** | **good** | **mixed** | **good** | **mixed** |
| B. Intent first: the model classifies, code fetches | mixed | good | good | good |
| C. A small query language the model writes | good | poor | mixed | good |

A answers follow-ups and multi-part questions, such as which of U201's nets are unrouted and how long they are. Its weakest axis is correctness: a 3B model will sometimes pick the wrong query or stop too early. That shows as an incomplete answer, never as a board change.

Rejected:
- **B** handles only one intent per question. It is kept as the small-model mode (Q13).
- **C** makes the model learn a syntax that exists nowhere else, so it would invent operators.

### Q5. How placement proposals are made

**B: code generates candidates, the model chooses and explains.**
- Code tries poses near each part's net centre, together with its companions (Section 13).
- It scores them with the placement score (11.4) and placement checks (11.1), and keeps the best five with no overlaps.
- The model picks up to three, ranks them against the user's goal in words (for example "keep the connector edge clear" or "shorten the bus"), and writes each suggestion's reason.
- The chosen candidates are shown as violet suggestions (11.10).
- Candidate generation runs in the task worker (9.6).

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. The model proposes poses directly | mixed | poor | mixed | poor |
| **B. Code generates candidates, the model chooses and explains** | **good** | **good** | **good** | **mixed** |
| C. Code-only optimiser; the model only explains | mixed | good | good | good |

B's weakest axis is cost: generating and scoring candidates for a large part takes time.

Rejected:
- **A** would mostly produce overlapping or off-board poses that code throws away, at several seconds each.
- **C** works, but it uses the model for nothing a score can't already say.

### Q6. Where part requirement tables come from

**B: drafted by the model from datasheet text, then reviewed.**

A table holds a part's rails, caps per pin, maximum distance, strapping pins and similar rules. Each drafted row shows the datasheet sentence it came from (and its page). Nothing is checked until the user confirms the row. Tables are stored in a sidecar file next to the board (`<board>.pcblive.json`) and edited in the Inspector. Q15 covers how datasheets are read.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. Written by hand in the sidecar file | poor | good | good | good |
| **B. Drafted by the model from datasheet text, reviewed row by row** | **good** | **mixed** | **mixed** | **mixed** |
| C. A library of common parts shipped with pcb-live | good | mixed | mixed | good |

B's weakest axis is risk: a confirmed row can still be wrong if the review is skimmed. The Inspector therefore keeps showing the quoted sentence beside each rule. An unconfirmed row checks nothing, so a wrong draft can't produce a false all-clear.

Rejected:
- **A:** typing tables by hand is the step people skip, so the check would rarely run.
- **C** means maintaining a parts database and trusting its accuracy for parts the user never checked.

### Q10. Where the model runs in the page

**B: in its own Web Worker** (WebLLM's worker engine), started on first use. Rust talks to it through a small JS shim with JSON messages, as it does with the existing workers (9.6). The answer streams back token by token.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. The page's main thread | poor | mixed | mixed | good |
| **B. Its own Web Worker** | **good** | **good** | **good** | **good** |
| C. A service worker shared across tabs | good | mixed | mixed | good |

B is best or tied on every axis.

Rejected:
- **A:** loading and generating would stall egui's frames, so the board would stutter while the assistant works.
- **C** saves memory with several tabs open, but browsers stop service workers, and they are harder to debug. One tab is the normal case.

### Q11. What happens without WebGPU, or before the model is downloaded

**B: fixed-text answers from templates.**

Explain on a DRC marker, an airwire or a part shows a written explanation for each marker or blocker type, filled in from the facts packet, with the same action buttons. Ask the board, placement goals and datasheet drafting say that they need the model.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. Hide the assistant features | poor | good | good | good |
| **B. Fixed-text answers from templates** | **good** | **good** | **good** | **good** |
| C. A CPU fallback (llama.cpp in wasm) with a smaller model | mixed | mixed | mixed | poor |

B is best or tied on every axis. The templates also serve as the model's examples and as the baseline the eval suite compares it against.

Rejected:
- **A** hides features that have useful answers even without a model.
- **C** means a second engine to maintain, and it is slow enough on a phone to frustrate.

### Q14. Which parts placement proposals cover

**B: selected parts, plus Find worst.** Select one or more parts, type a goal or leave it blank, and get up to three suggestions per part. **Find worst** ranks every part by its share of wire length and crossings, and proposes moves for the worst five.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. Selected parts only | good | good | good | good |
| **B. Selected parts, plus Find worst** | **good** | **good** | **good** | **mixed** |
| C. The whole board in one pass | mixed | mixed | poor | poor |

B's weakest axis is cost: the ranking is one cheap score pass, but five candidate searches take a few seconds.

Rejected:
- **A** assumes you already know which part is the problem.
- **C** moves so much at once that each suggestion can't be judged on its own, and the moves interact.

The user asked whether "jev" or "clef" would suit candidate generation. That led to Q20, and the outcome is recorded there.

### Q16. Which action buttons are offered when the web viewer is linked to KiCad

**B: no batch changes on a KiCad-linked bridge.**
- **Offered:** buttons that route one connection, move parts or reroute a single signal net.
- **Not offered:** rip-ups and reroutes of several nets or of power nets. The answer suggests them in words instead.

This applies when the viewer is connected to a bridge whose board came from the sync daemon (`BoardLoaded` source `KiCad10Ipc`).

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. The same buttons everywhere | good | good | poor | good |
| **B. No batch changes on a KiCad-linked bridge** | **good** | **good** | **good** | **good** |
| C. No board-changing buttons on a KiCad-linked bridge | poor | good | good | good |

B is best or tied on every axis. On 2026-12-06 one batch reroute on the A500 board reworked 49 nets in KiCad in a single step, four times more than were asked for, and had to be reverted.

The user may revisit this in favour of A. A would be justified if the eval suite shows the assistant's batch-change suggestions are reliably right, and rip-ups never remove more nets than the preview shows. Moving to A means turning a filter off, not a redesign.

Rejected:
- **A** relies on preview and undo, which don't make a many-net rip-up easy to judge.
- **C** removes the useful single-step buttons too.

### Q19. How the user chooses between models

**B: one active model, picked with evidence.**
- The settings list shows each model's eval-suite score per feature. The scores ship with pcb-live and are rerun whenever the list changes.
- A **Test on this device** button measures load time and answer speed locally.
- Each answer notes which model wrote it.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. One active model; the list shows sizes only | mixed | good | good | good |
| **B. One active model, picked with per-feature eval scores and a device test** | **good** | **good** | **good** | **mixed** |
| C. A model per feature, swapped as you move between features | mixed | mixed | mixed | poor |

B's weakest axis is cost: the eval suite has to be kept up and rerun when models change. The same suite is also how the features are tested.

This came from the user's question on Q9: whether some models are better for certain things, and whether we can tell when one would be most suitable. The eval suite answers it by measuring each feature, built from real boards, starting with the A500's markers, airwires and parts.

Rejected:
- **A** leaves the user guessing.
- **C:** each swap reloads 1–2 GB into GPU memory, causing pauses of several seconds, and it can run out of memory on smaller GPUs.

### Q20. Who makes the decision steps

**B: browser by default, with a cloud decision model as a later option.**

Decision steps go through one backend interface: picking a query type, picking action buttons and ranking placement candidates. In Section 14 the only backend is the browser model, using schema-constrained output, so it can only return an ID from code's list, with a probability where the engine provides one.

The user decided that the cloud option will be a separate, later **Cloudflare Workers AI integration** that adds all the cloud features at once:
- Clef (Cloudflare's decision model) for decision steps;
- fetching datasheets from parts' Datasheet URLs through a Worker;
- heavier datasheet parsing and OCR.

They would share one opt-in setting, one token, one data notice and one cloud-icon rule. Only facts packets and choices would ever be sent, never the board file.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. Browser only | mixed | good | good | good |
| **B. Browser by default, cloud decision model as an option** | **good** | **good** | **mixed** | **mixed** |
| C. Clef for every decision step | good | mixed | poor | mixed |

B's weakest axis is risk: once the cloud backend is switched on, design data leaves the browser, and the Clef product is early and may change.

Rejected:
- **A** leaves the faster, more reliable decision models out of reach.
- **C** makes a viewer that should work anywhere, including offline, depend on an early cloud product and a network connection.

### Q21. Build order

**B: four waves, each with its own acceptance gate.**
1. The base, plus Explain a DRC marker, Why won't this route and Review this part. The base is the model worker, facts packets, templates, action buttons with previews, and the eval suite. Templates must work before the model is added.
2. Ask the board, including the small-model mode.
3. Part requirement tables, with PDF reading.
4. Placement proposals and Find worst.

| Option | User experience | Technical correctness | Risk | Recurring cost |
|---|---|---|---|---|
| A. All at once, with one gate at the end | mixed | mixed | poor | good |
| **B. Four waves in this order, each gated** | **good** | **good** | **good** | **good** |
| C. Four waves, with tables before Ask the board | mixed | good | good | good |

B is best or tied on every axis.
- Wave 1 delivers the most useful features with the least new machinery, and builds everything later waves reuse, including the eval suite that measures them.
- Ask the board comes next because tables and proposals report their results through its queries.
- Proposals come last: they need Section 13's companions and the most new code.

Rejected:
- **A** has no intermediate gate, so problems show up late and all together.
- **C** builds tables before the query layer they report through.

## Routine choices

- **Q3, the model list:** a short list in settings, defaulting to a 3–4B model (Qwen or Phi class, 4-bit, with tool-calling support, about 2 GB). A 1–1.5B model (about 1 GB) is offered for weaker GPUs and tablets. The choice is remembered.
- **Q7, clicking an action button:** buttons that only look at things (select, zoom, highlight) run on click. A board change shows a preview first: a route as a dashed path, a move as a violet ghost, a rip-up as dimmed copper. It then offers Apply and Cancel. Apply runs the command as a normal viewer action, with checks and an undo entry.
- **Q8, where the assistant lives:**
  - an **Explain** button in the Inspector's DRC list, on a selected airwire and on a selected part, answering in the Inspector;
  - an **Assistant** tab in the bottom dock, beside Timeline and Lengths, for Ask the board, placement goals and part tables.
- **Q9, the download:** happens on first use, after asking. The first Explain or question shows the model's name and size, with Download and Not now. A progress bar appears in the Assistant tab, and the request runs once the model is ready. The model is then cached by the browser.
- **Q12, query groups for Ask the board:**
  - nets and parts: find, net info, part info;
  - routing state: unrouted airwires with their blockers, lengths and length groups (12.4), layer usage per net;
  - checks: DRC markers, the decoupling report (13.3), part-table misses, placement score and overlaps.

  Geometry queries are left out (items near a point, gaps, distances), because their coordinates are where small models slip. The Measure tool (12.9) covers that by hand.
- **Q13, the small model:** with the small model loaded, Ask the board switches to intent-first mode. The model picks one query type and the names in the question, code runs the query, and the model words the answer.
- **Q15, reading PDF datasheets:**
  - pdf.js extracts the text with page numbers, in the browser.
  - Code splits it into sections by headings and pages, and ranks them by keywords (VDD, decoupling, bypass, 100 nF, recommended operating, strapping, boot, layout).
  - A small embedding model (about 25–100 MB, run with Transformers.js) also ranks them by meaning. It is downloaded the first time a datasheet is added.
  - The best sections go to the model, each tagged with its page.
  - The extracted text and its index are kept in browser storage per part, so each datasheet is read only once.
  - No OCR.
- **Q17, names in answers:** code finds the part, pin and net names in an answer that exist on the board, and turns them into links that select and centre the item, as Find does (11.11). Names not on the board are struck through, which exposes made-up names.
- **Q18, conversation history:** the Assistant tab's conversation is kept per board in browser storage. Each answer is stamped with the board's seq, and marked out of date once the board has changed since.

## Verified facts

- **The web viewer:** a Trunk build of `pcb-viewer` (egui on a canvas), with two Web Workers running `pcb-worker` for routes and tasks. They exchange JSON `Request`/`Response` messages, not shared memory (SPEC 9.6). The model's worker follows the same pattern.
- **WebLLM:** needs WebGPU, which is available in Chrome and Edge on desktop and only partly in Safari and Firefox as of mid-2026. It can constrain output to a JSON schema, which the decision steps rely on.
- **Clef (Cloudflare):** a decision model that scores a fixed set of typed choices in a single pass and returns their probabilities.
  - Built on fine-tuned Qwen 9B and 27B backbones.
  - Hosted on Workers AI, with Apache 2.0 open weights.
  - Median latency is about 39 ms for Clef-flash.
  - Cloudflare states it does not retain or train on requests.
  - It doesn't run in a browser, and its weights are far beyond a 1–4B budget.
- **Jev (TypeSafe):** a hosted decision-model API with no weights and waitlist access. It can't produce free text, and its data policy isn't stated in the announcement.
- **A500 board, 2026-12-07:**
  - konnect's `audit_decoupling` doesn't follow the sheet hierarchy. Run per sheet, it reported 23 missing caps, 20 of them false.
  - A pad-to-cap distance check in code found the real problems: U201 has no cap within 11 mm, and U203's pins 18 and 31 are about 8 mm from the nearest cap.
  - pcb-bridge's own DRC reported 108 markers on a board where KiCad DRC found 0 errors.

## Risks

- **Small models give incomplete or wrong answers.** In Ask the board this shows as a partial answer, never a board change. Checked links (Q17) expose made-up names.
- **Part-table reviews may be skimmed** (Q6). The quoted sentence stays beside each rule.
- **Downloads:** the first model download is 1–2 GB, and the embedding model adds 25–100 MB.
- **Browser support:** WebGPU isn't available everywhere. Templates (Q11) cover the first three features without it.
- **Proposal quality** is limited by the candidate generator. The model can only choose among candidates that code produces.
- **Eval suite upkeep:** the suite must be kept current as models change (Q19). Stale scores would mislead model choice.
- **Bridge DRC:** pcb-bridge's DRC doesn't match KiCad's on the A500 board. Facts packets built from bridge DRC markers could explain errors KiCad doesn't report, so the eval suite should include KiCad-checked cases.

## Deferred

- **Cloudflare Workers AI integration** (Q15 thread, Q20 thread). A separate, later integration that adds all the cloud features together:
  - Clef as the backend for decision steps;
  - a Worker that fetches datasheets from parts' Datasheet URLs, since browsers block cross-origin PDF downloads;
  - heavier parsing, table extraction and OCR.

  It would share one opt-in setting, one token, one data notice and one cloud-icon rule. Reopen it once Section 14's backend interface exists. Measure first whether a typical datasheet fits the free plan's daily allowance.
- **Allowing batch changes on a KiCad-linked bridge** (Q16, option A). Reopen if the eval suite shows batch-change suggestions are reliably right, and rip-ups match their previews.
- **Geometry queries for Ask the board** (Q12, option C). Reopen if users keep asking "what's next to …" questions that the other groups can't answer.
- **OCR for scanned datasheets** (Q15, option C). Belongs to the Workers AI integration.

## Open threads

- "jev" and "clef" first came up without links. They turned out to be TypeSafe's Jev and Cloudflare's Clef, and were settled by Q20.
