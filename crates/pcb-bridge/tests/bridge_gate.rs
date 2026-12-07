//! Milestone 4 gate: spawn `pcb-bridge --mcp-stdio`, load and route a board
//! over JSON-RPC, and check what WebSocket clients receive.

use std::process::Stdio;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use pcb_core::{
    BoardEvent, BridgeCommand, DemoBoardGenerator, EventEnvelope, LayerId, RouteOptions, RouterStatus, WsClientMessage,
    WsServerMessage,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(120);

struct Bridge {
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    url: String,
    next_id: u64,
}

impl Bridge {
    async fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pcb-bridge"))
            .args(["--mcp-stdio", "--ws-port", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn pcb-bridge");
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let url = timeout(WAIT, async {
            while let Some(line) = stderr.next_line().await.unwrap() {
                if let Some(rest) = line.strip_prefix("pcb-bridge: listening on ") {
                    return rest.trim().to_string();
                }
            }
            panic!("pcb-bridge exited before listening");
        })
        .await
        .expect("bridge start-up");
        // Keep draining stderr so the child never blocks on it.
        tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { _child: child, stdin, stdout, url, next_id: 0 }
    }

    async fn send(&mut self, v: Value) {
        let mut line = v.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    /// Send a request and wait for the response with its id. Every stdout
    /// line must be JSON-RPC (stdout hygiene).
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
        timeout(WAIT, async {
            loop {
                let line = self.stdout.next_line().await.unwrap().expect("stdout closed");
                let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON on stdout: {line:?}: {e}"));
                assert_eq!(v["jsonrpc"], "2.0", "{line}");
                if v["id"] == json!(id) {
                    return v;
                }
            }
        })
        .await
        .expect("MCP response")
    }

    /// Call a tool; panics on a protocol or tool error. Returns the
    /// tool's JSON result.
    async fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({ "name": name, "arguments": args })).await;
        assert!(r.get("error").is_none(), "{name}: {r}");
        let result = &r["result"];
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        assert_eq!(result["isError"], false, "{name} failed: {text}");
        serde_json::from_str(text).unwrap()
    }

    async fn tool_error(&mut self, name: &str, args: Value) -> String {
        let r = self.request("tools/call", json!({ "name": name, "arguments": args })).await;
        assert_eq!(r["result"]["isError"], true, "{name} should fail: {r}");
        r["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }
}

async fn ws_connect(url: &str) -> Ws {
    tokio_tungstenite::connect_async(url).await.expect("ws connect").0
}

async fn next_msg(ws: &mut Ws) -> WsServerMessage {
    loop {
        let m = timeout(WAIT, ws.next()).await.expect("ws frame").expect("ws open").expect("ws ok");
        if let Message::Text(t) = m {
            return serde_json::from_str(t.as_str()).expect("WsServerMessage");
        }
    }
}

/// Events until `ReplayComplete`.
async fn read_replay(ws: &mut Ws) -> (Vec<EventEnvelope>, u64) {
    let mut events = Vec::new();
    loop {
        match next_msg(ws).await {
            WsServerMessage::Event(env) => events.push(env),
            WsServerMessage::ReplayComplete { latest_seq } => return (events, latest_seq),
            WsServerMessage::Error { message } => panic!("bridge error: {message}"),
            WsServerMessage::RouterState(_) => panic!("RouterState before ReplayComplete"),
        }
    }
}

/// Live events until one matches `stop`.
async fn read_until(ws: &mut Ws, stop: impl Fn(&BoardEvent) -> bool) -> Vec<EventEnvelope> {
    let mut events = Vec::new();
    loop {
        match next_msg(ws).await {
            WsServerMessage::Event(env) => {
                let done = stop(&env.event);
                events.push(env);
                if done {
                    return events;
                }
            }
            WsServerMessage::ReplayComplete { .. } | WsServerMessage::RouterState(_) => {}
            WsServerMessage::Error { message } => panic!("bridge error: {message}"),
        }
    }
}

fn kind(e: &BoardEvent) -> &'static str {
    e.kind()
}

fn assert_monotonic(events: &[EventEnvelope]) {
    for w in events.windows(2) {
        assert!(w[1].seq > w[0].seq, "seq went {} -> {}", w[0].seq, w[1].seq);
    }
}

/// The demo board written as a `.kicad_pcb` for `pcb_load_board`.
fn demo_file(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("pcb-bridge-gate-{tag}-{}.kicad_pcb", std::process::id()));
    std::fs::write(&path, pcb_core::write_kicad_pcb(&DemoBoardGenerator::new().board())).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_route_reaches_websocket_clients_in_order() {
    let mut bridge = Bridge::spawn().await;

    // A viewer that is already watching: empty replay, then live events.
    let mut early = ws_connect(&bridge.url).await;
    let (replay, latest) = read_replay(&mut early).await;
    assert!(replay.is_empty());
    assert_eq!(latest, 0);

    let init = bridge
        .request("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "gate", "version": "0" } }))
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "pcb-live");
    bridge.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;
    let tools = bridge.request("tools/list", json!({})).await;
    let mut names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "pcb_annotate",
            "pcb_get_board_summary",
            "pcb_load_board",
            "pcb_move_footprint",
            "pcb_ripup_nets",
            "pcb_route_connection",
            "pcb_run_route_stage",
            "pcb_suggest_placement"
        ]
    );

    let path = demo_file("route");
    let loaded = bridge.tool("pcb_load_board", json!({ "path": path.to_string_lossy() })).await;
    assert!(loaded["footprints"].as_u64().unwrap() > 0, "{loaded}");
    assert!(loaded["nets"].as_u64().unwrap() > 0, "{loaded}");
    assert!(loaded["width_mm"].as_f64().unwrap() > 0.0, "{loaded}");

    let stage = bridge
        .tool(
            "pcb_run_route_stage",
            json!({ "stage_id": "gate-1", "label": "Gate route", "nets": [], "trace_width_mm": 0.2, "clearance_mm": 0.127, "emit_wavefront": true }),
        )
        .await;
    assert_eq!(stage["stage_id"], "gate-1");
    assert!(stage["routed_nets"].as_u64().unwrap() > 0, "{stage}");
    assert_eq!(stage["unrouted_nets"], 0, "{stage}");
    assert_eq!(stage["drc_violations"], 0, "{stage}");

    // A late-joining viewer: the whole run replayed, then ReplayComplete.
    let mut late = ws_connect(&bridge.url).await;
    let (replay, latest) = read_replay(&mut late).await;
    assert_monotonic(&replay);
    assert_eq!(replay.last().unwrap().seq, latest);
    assert_eq!(latest, stage["completed_seq"].as_u64().unwrap());
    let kinds: Vec<&str> = replay.iter().map(|e| kind(&e.event)).collect();
    assert_eq!(kinds.first(), Some(&"BoardLoaded"));
    assert_eq!(kinds.get(1), Some(&"StageStarted"));
    assert_eq!(kinds.last(), Some(&"StageCompleted"));
    let first_seg = kinds.iter().position(|k| *k == "SegmentAdded").expect("a SegmentAdded");
    assert!(first_seg > 1 && first_seg < kinds.len() - 1);
    assert!(kinds.contains(&"SearchWavefront"), "emit_wavefront was set");

    // The early viewer saw exactly the same events live.
    let live = read_until(&mut early, |e| matches!(e, BoardEvent::StageCompleted { .. })).await;
    let seqs = |v: &[EventEnvelope]| v.iter().map(|e| e.seq).collect::<Vec<_>>();
    assert_eq!(seqs(&live), seqs(&replay));

    let summary = bridge.tool("pcb_get_board_summary", json!({})).await;
    assert!(summary["unrouted_nets"].as_array().unwrap().is_empty(), "{summary}");
    assert!(summary["total_track_length_mm"].as_f64().unwrap() > 0.0);
    let _ = std::fs::remove_file(path);
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_and_commands_edit_the_board() {
    let mut bridge = Bridge::spawn().await;
    bridge.request("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {} })).await;
    let mut ws = ws_connect(&bridge.url).await;
    read_replay(&mut ws).await;

    assert!(bridge.tool_error("pcb_run_route_stage", json!({ "stage_id": "x", "label": "x", "nets": [], "trace_width_mm": 0.2, "clearance_mm": 0.127, "emit_wavefront": false })).await.contains("no board"));

    // A client command loads the demo board and routes a net.
    let demo = WsClientMessage::Command(BridgeCommand::LoadDemoBoard);
    ws.send(Message::text(serde_json::to_string(&demo).unwrap())).await.unwrap();
    read_until(&mut ws, |e| matches!(e, BoardEvent::BoardLoaded(_))).await;
    let before = bridge.tool("pcb_get_board_summary", json!({})).await;
    let net = before["unrouted_nets"][0].as_str().unwrap().to_string();
    let reroute = WsClientMessage::Command(BridgeCommand::RerouteNets { net_names: vec![net.clone()], options: None });
    ws.send(Message::text(serde_json::to_string(&reroute).unwrap())).await.unwrap();
    let run = read_until(&mut ws, |e| matches!(e, BoardEvent::StageCompleted { .. })).await;
    assert!(run.iter().any(|e| matches!(e.event, BoardEvent::SegmentAdded(_))));
    let after = bridge.tool("pcb_get_board_summary", json!({})).await;
    assert!(after["routed_nets"].as_array().unwrap().iter().any(|n| n == &json!(net)), "{after}");

    // Rip it up again.
    let ripped = bridge.tool("pcb_ripup_nets", json!({ "nets": [net] })).await;
    assert_eq!(ripped["ripped_up"][0], json!(net));
    read_until(&mut ws, |e| matches!(e, BoardEvent::NetRippedUp { .. })).await;
    assert!(bridge.tool_error("pcb_ripup_nets", json!({ "nets": ["NOPE"] })).await.contains("unknown nets"));

    // Route one airwire of it (SPEC 12.1).
    let board = DemoBoardGenerator::new().board();
    let id = board.net_id(&net).unwrap();
    let wire = pcb_core::compute_ratsnest(&board)[&id][0].clone();
    let one = bridge
        .tool(
            "pcb_route_connection",
            json!({ "net": net, "from_x": wire.from[0], "from_y": wire.from[1], "to_x": wire.to[0], "to_y": wire.to[1] }),
        )
        .await;
    assert_eq!(one["routed_nets"], json!(1), "{one}");
    read_until(&mut ws, |e| matches!(e, BoardEvent::StageCompleted { .. })).await;
    assert!(bridge.tool_error("pcb_route_connection", json!({ "net": "NOPE", "from_x": 0, "from_y": 0, "to_x": 1, "to_y": 1 })).await.contains("unknown nets"));
    bridge.tool("pcb_ripup_nets", json!({ "nets": [net] })).await;
    read_until(&mut ws, |e| matches!(e, BoardEvent::NetRippedUp { .. })).await;

    // Move a footprint with auto_reroute: FootprintMoved, then a reroute stage.
    let (reference, fp) = board
        .footprints
        .iter()
        .find(|(_, f)| f.pads.iter().any(|p| board.net_name(p.net_id).is_some_and(|n| n == net)))
        .unwrap();
    let moved = bridge
        .tool(
            "pcb_move_footprint",
            json!({ "reference": reference, "x_mm": fp.position[0] + 0.5, "y_mm": fp.position[1], "rotation_deg": fp.rotation_deg, "auto_reroute": true }),
        )
        .await;
    assert!(moved["nets"].as_array().unwrap().contains(&json!(net)), "{moved}");
    assert!(moved["reroute"]["routed_nets"].as_u64().is_some(), "{moved}");
    let events = read_until(&mut ws, |e| matches!(e, BoardEvent::StageCompleted { .. })).await;
    assert_eq!(kind(&events[0].event), "FootprintMoved");

    // Annotations.
    let a = bridge.tool("pcb_annotate", json!({ "id": "n1", "x_mm": 1.0, "y_mm": 2.0, "text": "tight here", "severity": "warning" })).await;
    let ev = read_until(&mut ws, |e| matches!(e, BoardEvent::AnnotationAdded { .. })).await;
    assert_eq!(ev.last().unwrap().seq, a["seq"].as_u64().unwrap());

    // A bad frame gets an Error back, and the connection stays usable.
    ws.send(Message::text("{\"type\":\"Nope\"}")).await.unwrap();
    loop {
        match next_msg(&mut ws).await {
            WsServerMessage::Error { .. } => break,
            WsServerMessage::RouterState(_) => {}
            other => panic!("expected an Error, got {other:?}"),
        }
    }

    // Unknown methods are JSON-RPC errors; ping works.
    let r = bridge.request("no/such", json!({})).await;
    assert_eq!(r["error"]["code"], -32601);
    let r = bridge.request("ping", json!({})).await;
    assert_eq!(r["result"], json!({}));
}

async fn command(ws: &mut Ws, cmd: BridgeCommand) {
    ws.send(Message::text(serde_json::to_string(&WsClientMessage::Command(cmd)).unwrap())).await.unwrap();
}

/// Frames until a `RouterState` matching `want` (events are returned).
async fn until_state(ws: &mut Ws, want: impl Fn(&RouterStatus) -> bool) -> Vec<EventEnvelope> {
    let mut events = Vec::new();
    loop {
        match next_msg(ws).await {
            WsServerMessage::RouterState(s) if want(&s) => return events,
            WsServerMessage::Event(e) => events.push(e),
            WsServerMessage::Error { message } => panic!("bridge error: {message}"),
            _ => {}
        }
    }
}

/// Everything that arrives within `quiet`.
async fn drain(ws: &mut Ws, quiet: Duration) -> Vec<WsServerMessage> {
    let mut out = Vec::new();
    while let Ok(Some(Ok(m))) = timeout(quiet, ws.next()).await {
        if let Message::Text(t) = m {
            out.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn viewer_pauses_steps_and_sets_route_options() {
    let bridge = Bridge::spawn().await;
    let mut ws = ws_connect(&bridge.url).await;
    read_replay(&mut ws).await;
    // The state comes right after ReplayComplete.
    assert_eq!(next_msg(&mut ws).await, WsServerMessage::RouterState(RouterStatus::default()));

    command(&mut ws, BridgeCommand::CancelRoute).await;
    match next_msg(&mut ws).await {
        WsServerMessage::Error { message } => assert!(message.contains("no route"), "{message}"),
        other => panic!("{other:?}"),
    }

    command(&mut ws, BridgeCommand::LoadDemoBoard).await;
    read_until(&mut ws, |e| matches!(e, BoardEvent::BoardLoaded(_))).await;
    command(&mut ws, BridgeCommand::SetRouterPaused { paused: true }).await;
    until_state(&mut ws, |s| s.paused && !s.running).await;

    // Route everything on F.Cu only, without wavefronts; it starts paused.
    let options = RouteOptions { excluded_layers: Some(vec![LayerId::BCu]), wavefront_interval: Some(0), ..Default::default() };
    command(&mut ws, BridgeCommand::RerouteNets { net_names: vec![], options: Some(options) }).await;
    until_state(&mut ws, |s| s.running && s.paused).await;
    let idle = drain(&mut ws, Duration::from_millis(400)).await;
    assert!(idle.is_empty(), "a paused route sent {idle:?}");

    // One net, then it stops again.
    command(&mut ws, BridgeCommand::StepNet).await;
    let stepped = drain(&mut ws, Duration::from_millis(600)).await;
    let mut nets = std::collections::BTreeSet::new();
    for m in &stepped {
        if let WsServerMessage::Event(e) = m {
            if let BoardEvent::SegmentAdded(seg) = &e.event {
                nets.insert(seg.net_id);
            }
            assert!(!matches!(e.event, BoardEvent::StageCompleted { .. }), "ran to the end while paused");
        }
    }
    assert_eq!(nets.len(), 1, "one step should route one net: {stepped:?}");

    // Resume: runs to the end, all on F.Cu with no vias.
    command(&mut ws, BridgeCommand::SetRouterPaused { paused: false }).await;
    let rest = until_state(&mut ws, |s| !s.running).await;
    assert!(rest.iter().any(|e| matches!(e.event, BoardEvent::StageCompleted { .. })));
    let all = stepped.iter().filter_map(|m| match m { WsServerMessage::Event(e) => Some(e), _ => None }).chain(rest.iter());
    for e in all {
        match &e.event {
            BoardEvent::SegmentAdded(s) => assert_eq!(s.layer, LayerId::FCu),
            BoardEvent::ViaPlaced(_) => panic!("via with B.Cu excluded"),
            BoardEvent::SearchWavefront { .. } => panic!("wavefronts were off"),
            _ => {}
        }
    }

    // Cancel stops a paused route early.
    command(&mut ws, BridgeCommand::SetRouterPaused { paused: true }).await;
    command(&mut ws, BridgeCommand::RerouteNets { net_names: vec![], options: Some(RouteOptions { route_power_nets: Some(true), ..Default::default() }) }).await;
    until_state(&mut ws, |s| s.running).await;
    command(&mut ws, BridgeCommand::CancelRoute).await;
    let end = until_state(&mut ws, |s| !s.running).await;
    assert!(end.iter().any(|e| matches!(e.event, BoardEvent::StageCompleted { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn suggestions_drc_and_placement_summary() {
    let mut bridge = Bridge::spawn().await;
    bridge.request("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {} })).await;
    let mut ws = ws_connect(&bridge.url).await;
    read_replay(&mut ws).await;
    let demo = WsClientMessage::Command(BridgeCommand::LoadDemoBoard);
    ws.send(Message::text(serde_json::to_string(&demo).unwrap())).await.unwrap();
    read_until(&mut ws, |e| matches!(e, BoardEvent::BoardLoaded(_))).await;

    let board = DemoBoardGenerator::new().board();
    let (r, fp) = board.footprints.iter().next().unwrap();
    let other = board.footprints.values().nth(1).unwrap();
    // On top of another part: the suggestion reports the overlap.
    let s = bridge
        .tool(
            "pcb_suggest_placement",
            json!({ "id": "s1", "reference": r, "x_mm": other.position[0], "y_mm": other.position[1], "rotation_deg": fp.rotation_deg, "reason": "test" }),
        )
        .await;
    assert!(s["issues"].as_str().unwrap().contains("overlaps"), "{s}");
    read_until(&mut ws, |e| matches!(e, BoardEvent::PlacementSuggested { .. })).await;
    assert!(bridge.tool_error("pcb_suggest_placement", json!({ "id": "s2", "reference": r, "x_mm": 0, "y_mm": 0, "rotation_deg": 0, "layer": "In1.Cu", "reason": "x" })).await.contains("F.Cu or B.Cu"));

    // DRC from a client command.
    let drc = WsClientMessage::Command(BridgeCommand::RunDrc { options: None });
    ws.send(Message::text(serde_json::to_string(&drc).unwrap())).await.unwrap();
    read_until(&mut ws, |e| matches!(e, BoardEvent::DrcReported { .. })).await;

    let sum = bridge.tool("pcb_get_board_summary", json!({})).await;
    assert_eq!(sum["suggestions"][0]["status"], json!("Pending"), "{sum}");
    assert!(sum["placement_score"]["wire_mm"].as_f64().unwrap() > 0.0);
    assert_eq!(sum["overlaps"], json!([]));
    assert_eq!(sum["drc_markers"], json!(0));
    assert!(sum["drc_warnings"].is_u64(), "{sum}");
    assert!(sum["decoupling"].is_array() && sum["companions"].is_object(), "{sum}");
}
