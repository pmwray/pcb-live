//! Claude Code MCP server over stdio (SPEC 6.2): newline-delimited
//! JSON-RPC 2.0. stdout carries only protocol frames; logs go to stderr.

use std::io::Write;
use std::sync::Arc;

use pcb_core::{Connection, EventSource, LayerId, Severity};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::engine::{Engine, StageRequest};

const PROTOCOL_VERSION: &str = "2025-06-18";

/// Serve until stdin closes.
pub async fn serve_stdio(engine: Arc<Engine>) {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    // One writer, so concurrent responses never interleave on stdout.
    let writer = tokio::task::spawn_blocking(move || {
        let stdout = std::io::stdout();
        while let Some(line) = out_rx.blocking_recv() {
            let mut lock = stdout.lock();
            if writeln!(lock, "{line}").and_then(|_| lock.flush()).is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = out_tx.send(error_response(Value::Null, -32700, &format!("parse error: {e}")).to_string());
                continue;
            }
        };
        let engine = engine.clone();
        let out = out_tx.clone();
        // Each request on its own task: a long route does not block ping
        // or other tools.
        tokio::spawn(async move {
            if let Some(resp) = handle(&engine, msg).await {
                let _ = out.send(resp.to_string());
            }
        });
    }
    eprintln!("pcb-bridge: stdin closed, MCP server stopping");
    drop(out_tx);
    let _ = writer.await;
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Handle one message; `None` for notifications.
pub async fn handle(engine: &Engine, msg: Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let id = id?; // notifications (initialized, cancelled, ...) get no reply
    let result = match method.as_str() {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "pcb-live", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "pcb-live drives a live PCB viewer. Load a board with pcb_load_board, then route, move footprints, rip up nets and annotate; every change streams to connected pcb-viewer windows (ws://127.0.0.1:9420).",
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_list() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            Ok(match call_tool(engine, name, &args).await {
                Ok(v) => json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
                    "isError": false,
                }),
                Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
            })
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err((code, m)) => error_response(id, code, &m),
    })
}

fn tool_list() -> Value {
    let nets = json!({ "type": "array", "items": { "type": "string" } });
    json!([
        {
            "name": "pcb_load_board",
            "description": "Parse a .kicad_pcb file and publish it to the live viewer (BoardLoaded). Returns footprint and net counts and the board size.",
            "inputSchema": { "type": "object", "properties": {
                "path": { "type": "string", "description": "Path to a .kicad_pcb file" } },
                "required": ["path"] }
        },
        {
            "name": "pcb_move_footprint",
            "description": "Move and rotate a footprint (FootprintMoved). With auto_reroute, its signal nets are ripped up and rerouted live.",
            "inputSchema": { "type": "object", "properties": {
                "reference": { "type": "string" },
                "x_mm": { "type": "number" }, "y_mm": { "type": "number" },
                "rotation_deg": { "type": "number" },
                "auto_reroute": { "type": "boolean" },
                "keep_valid_copper": { "type": "boolean", "description": "Reroute only the copper the move broke (default false: rip up the part's nets)" },
                "move_companions": { "type": "boolean", "description": "Move the part's decoupling caps and KiCad group members with it, by the same transform (default true)" } },
                "required": ["reference", "x_mm", "y_mm", "rotation_deg", "auto_reroute"] }
        },
        {
            "name": "pcb_run_route_stage",
            "description": "Route nets with the embedded KiCadRoutingTools router, streaming tracks, vias and search wavefronts to the viewer. An empty nets list routes every unfinished signal net. Returns the stage metrics.",
            "inputSchema": { "type": "object", "properties": {
                "stage_id": { "type": "string" },
                "label": { "type": "string" },
                "nets": nets,
                "trace_width_mm": { "type": "number" },
                "clearance_mm": { "type": "number" },
                "emit_wavefront": { "type": "boolean" },
                "excluded_layers": { "type": "array", "items": { "type": "string" },
                    "description": "Copper layers to keep free of tracks, e.g. [\"In1.Cu\"] (default: the bridge's --exclude-layers)" },
                "via_cost": { "type": "number", "description": "Via penalty in grid steps (default 50)" },
                "keep_valid_copper": { "type": "boolean", "description": "Keep each net's copper that is still good and route only what is missing (default false)" } },
                "required": ["stage_id", "label", "nets", "trace_width_mm", "clearance_mm", "emit_wavefront"] }
        },
        {
            "name": "pcb_route_connection",
            "description": "Route one airwire of a net: from the net's copper group nearest (from_x, from_y) to the group nearest (to_x, to_y). Nothing is ripped up and the net's other airwires are left alone. Returns the stage metrics.",
            "inputSchema": { "type": "object", "properties": {
                "net": { "type": "string" },
                "from_x": { "type": "number" }, "from_y": { "type": "number" },
                "to_x": { "type": "number" }, "to_y": { "type": "number" } },
                "required": ["net", "from_x", "from_y", "to_x", "to_y"] }
        },
        {
            "name": "pcb_ripup_nets",
            "description": "Remove all tracks and vias of the named nets (NetRippedUp per net).",
            "inputSchema": { "type": "object", "properties": { "nets": nets }, "required": ["nets"] }
        },
        {
            "name": "pcb_annotate",
            "description": "Pin a note on the live canvas, e.g. to mark congestion, placement rationale or a DRC issue.",
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "string" },
                "x_mm": { "type": "number" }, "y_mm": { "type": "number" },
                "text": { "type": "string" },
                "severity": { "type": "string", "enum": ["info", "warning", "error"] } },
                "required": ["id", "x_mm", "y_mm", "text", "severity"] }
        },
        {
            "name": "pcb_get_board_summary",
            "description": "Routed and unrouted net names, total track length, via count, the bounding box of each unrouted net's airwires, the placement score (MST wire length and crossings), overlapping courtyards, placement suggestions with their status, the latest DRC violation count (drc_markers) and decoupling warning count (drc_warnings), the decoupling issues, and each part's companions.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "pcb_suggest_placement",
            "description": "Propose a new position for a footprint. The viewer shows it as a ghost the user can accept or reject; nothing moves until they do. The same id again replaces the earlier suggestion. Returns placement issues and the change in wire length and crossings.",
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "string" },
                "reference": { "type": "string" },
                "x_mm": { "type": "number" }, "y_mm": { "type": "number" },
                "rotation_deg": { "type": "number" },
                "layer": { "type": "string", "enum": ["F.Cu", "B.Cu"], "description": "Side (default: the part's current side)" },
                "reason": { "type": "string" } },
                "required": ["id", "reference", "x_mm", "y_mm", "rotation_deg", "reason"] }
        }
    ])
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing string argument '{key}'"))
}

fn num_arg(args: &Value, key: &str) -> Result<f64, String> {
    args.get(key).and_then(Value::as_f64).ok_or_else(|| format!("missing number argument '{key}'"))
}

fn names_arg(args: &Value, key: &str) -> Result<Vec<String>, String> {
    let arr = args.get(key).and_then(Value::as_array).ok_or_else(|| format!("missing array argument '{key}'"))?;
    arr.iter()
        .map(|v| v.as_str().map(str::to_string).ok_or_else(|| format!("'{key}' must hold strings")))
        .collect()
}

fn layers_arg(args: &Value) -> Result<Option<Vec<LayerId>>, String> {
    if args.get("excluded_layers").is_none_or(Value::is_null) {
        return Ok(None);
    }
    names_arg(args, "excluded_layers")?
        .iter()
        .map(|n| LayerId::from_kicad_name(n).filter(LayerId::is_copper).ok_or_else(|| format!("not a copper layer: {n}")))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

async fn call_tool(engine: &Engine, name: &str, args: &Value) -> Result<Value, String> {
    let src = EventSource::ClaudeCode;
    match name {
        "pcb_load_board" => engine.load_board(str_arg(args, "path")?, src).await,
        "pcb_move_footprint" => {
            let reference = str_arg(args, "reference")?;
            let m = engine.move_footprint(
                reference,
                num_arg(args, "x_mm")?,
                num_arg(args, "y_mm")?,
                num_arg(args, "rotation_deg")?,
                args.get("move_companions").and_then(Value::as_bool).unwrap_or(true),
                src,
            )?;
            let (nets, vacated_pads) = (m.nets, m.vacated_pads);
            let mut v = json!({ "reference": reference, "nets": nets, "moved": m.moved, "stayed": m.stayed });
            if args.get("auto_reroute").and_then(Value::as_bool).unwrap_or(false) {
                let req = StageRequest {
                    label: Some(format!("Reroute after moving {reference}")),
                    nets: nets.clone(),
                    keep_valid_copper: args.get("keep_valid_copper").and_then(Value::as_bool),
                    vacated_pads,
                    ..Default::default()
                };
                v["reroute"] = match engine.reroute(req, src).await {
                    Ok(r) => serde_json::to_value(r).unwrap_or_default(),
                    Err(e) => json!({ "skipped": e }),
                };
            }
            Ok(v)
        }
        "pcb_run_route_stage" => {
            let req = StageRequest {
                stage_id: Some(str_arg(args, "stage_id")?.to_string()),
                label: Some(str_arg(args, "label")?.to_string()),
                nets: names_arg(args, "nets")?,
                trace_width_mm: Some(num_arg(args, "trace_width_mm")?),
                clearance_mm: Some(num_arg(args, "clearance_mm")?),
                via_cost: args.get("via_cost").and_then(Value::as_f64).map(|c| c.round() as i32),
                excluded_layers: layers_arg(args)?,
                emit_wavefront: args.get("emit_wavefront").and_then(Value::as_bool).unwrap_or(false),
                keep_valid_copper: args.get("keep_valid_copper").and_then(Value::as_bool),
                ..Default::default()
            };
            let r = engine.run_stage(req, src).await?;
            serde_json::to_value(r).map_err(|e| e.to_string())
        }
        "pcb_route_connection" => {
            let net = str_arg(args, "net")?.to_string();
            let req = StageRequest {
                label: Some(format!("Route connection {net}")),
                connection: Some(Connection {
                    net_name: net,
                    from: [num_arg(args, "from_x")?, num_arg(args, "from_y")?],
                    to: [num_arg(args, "to_x")?, num_arg(args, "to_y")?],
                }),
                ..Default::default()
            };
            let r = engine.run_stage(req, src).await?;
            serde_json::to_value(r).map_err(|e| e.to_string())
        }
        "pcb_ripup_nets" => {
            let nets = engine.rip_up(&names_arg(args, "nets")?, src)?;
            Ok(json!({ "ripped_up": nets }))
        }
        "pcb_annotate" => {
            let severity = match str_arg(args, "severity")? {
                "info" => Severity::Info,
                "warning" => Severity::Warning,
                "error" => Severity::Error,
                s => return Err(format!("severity must be info, warning or error, not '{s}'")),
            };
            let seq = engine.annotate(
                str_arg(args, "id")?,
                num_arg(args, "x_mm")?,
                num_arg(args, "y_mm")?,
                str_arg(args, "text")?,
                severity,
                src,
            );
            Ok(json!({ "seq": seq }))
        }
        "pcb_get_board_summary" => Ok(engine.summary()),
        "pcb_suggest_placement" => {
            let layer = match args.get("layer").and_then(Value::as_str) {
                None => None,
                Some(n) => Some(
                    LayerId::from_kicad_name(n)
                        .filter(|l| *l == LayerId::FCu || *l == LayerId::BCu)
                        .ok_or_else(|| format!("layer must be F.Cu or B.Cu, not '{n}'"))?,
                ),
            };
            engine.suggest_placement(
                str_arg(args, "id")?,
                str_arg(args, "reference")?,
                num_arg(args, "x_mm")?,
                num_arg(args, "y_mm")?,
                num_arg(args, "rotation_deg")?,
                layer,
                str_arg(args, "reason")?,
                src,
            )
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}
