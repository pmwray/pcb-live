//! `pcb-bridge --ws-port 9420 [--mcp-stdio]`
//!
//! stdout belongs to the MCP protocol; everything else goes to stderr.

use clap::Parser;
use pcb_bridge::{RouteDefaults, ws};
use pcb_core::{EventSource, LayerId};

#[derive(Parser, Debug)]
#[command(name = "pcb-bridge", version, about = "pcb-live WebSocket hub and Claude Code MCP server")]
struct Args {
    /// WebSocket port (0 picks a free one; the real port is logged).
    #[arg(long, default_value_t = 9420)]
    ws_port: u16,
    /// Address to listen on. `0.0.0.0` lets a phone or tablet on the same
    /// network connect; the bridge has no authentication, so only do that
    /// on a trusted network or a VPN such as Tailscale.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Also serve MCP (JSON-RPC 2.0) on stdin/stdout; exits when stdin closes.
    #[arg(long)]
    mcp_stdio: bool,
    /// Load this .kicad_pcb at start-up.
    #[arg(long, value_name = "PATH")]
    load: Option<String>,
    /// Load the demo board at start-up.
    #[arg(long, conflicts_with = "load")]
    demo: bool,
    /// Copper layers the router keeps free of tracks, comma-separated
    /// ("" for none).
    #[arg(long, default_value = "In1.Cu", value_delimiter = ',')]
    exclude_layers: Vec<String>,
    /// Let reroutes (RerouteNets, auto_reroute) route GND, +3V3 and other
    /// power nets too.
    #[arg(long)]
    route_power_nets: bool,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let mut excluded = Vec::new();
    for name in args.exclude_layers.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        match LayerId::from_kicad_name(name).filter(LayerId::is_copper) {
            Some(l) => excluded.push(l),
            None => {
                eprintln!("pcb-bridge: --exclude-layers: not a copper layer: {name}");
                std::process::exit(2);
            }
        }
    }
    let engine = pcb_bridge::engine(RouteDefaults {
        excluded_layers: excluded,
        route_power_nets: args.route_power_nets,
        ..RouteDefaults::default()
    });

    match pcb_bridge::bind(&args.host, args.ws_port).await {
        Ok(listener) => {
            let addr = listener.local_addr().map(|a| a.to_string()).unwrap_or_default();
            eprintln!("pcb-bridge: listening on ws://{addr}");
            tokio::spawn(ws::serve(listener, engine.clone()));
        }
        Err(e) if args.mcp_stdio => {
            // Keep the MCP tools working; viewers just can't watch this instance.
            eprintln!("pcb-bridge: cannot listen on {}:{} ({e}); MCP only, no viewers", args.host, args.ws_port);
        }
        Err(e) => {
            eprintln!("pcb-bridge: cannot listen on {}:{}: {e}", args.host, args.ws_port);
            std::process::exit(1);
        }
    }

    if let Some(path) = &args.load {
        match engine.load_board(path, EventSource::ClaudeCode).await {
            Ok(v) => eprintln!("pcb-bridge: loaded {path}: {v}"),
            Err(e) => eprintln!("pcb-bridge: {e}"),
        }
    } else if args.demo {
        engine.load_demo(EventSource::DemoGenerator);
        eprintln!("pcb-bridge: loaded the demo board");
    }

    if args.mcp_stdio {
        pcb_bridge::mcp::serve_stdio(engine).await;
    } else {
        let _ = tokio::signal::ctrl_c().await;
        eprintln!("pcb-bridge: stopping");
    }
}
