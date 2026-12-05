//! Route a `.kicad_pcb` with the embedded router and print a summary.
//!
//!     cargo run --release -p pcb-router --example route_file -- board.kicad_pcb [--exclude In1.Cu] [--power]
//!
//! The board file is only read.

use std::time::Instant;

use pcb_core::{parse_kicad_pcb, BoardEvent, LayerId};
use pcb_router::{RouteConfig, RouteSession};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: route_file <board.kicad_pcb> [--exclude LAYER]... [--power]");
        std::process::exit(2);
    };
    let mut cfg = RouteConfig::default();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--exclude" => {
                i += 1;
                cfg.excluded_layers.push(LayerId::from_kicad_name(&args[i]).expect("layer name"));
            }
            "--power" => cfg.skip_power_nets = false,
            a => panic!("unknown argument {a}"),
        }
        i += 1;
    }
    let text = std::fs::read_to_string(path).expect("read board");
    let t0 = Instant::now();
    let board = parse_kicad_pcb(&text, path).expect("parse board");
    let mut session = RouteSession::new(&board, cfg);
    eprintln!("parsed and prepared in {:.2?}; {} nets to route", t0.elapsed(), session.nets_left());
    let t1 = Instant::now();
    let mut waves = 0usize;
    while !session.is_finished() {
        session.advance(250, &mut |e: BoardEvent| {
            match &e {
                BoardEvent::AnnotationAdded { text, .. } => eprintln!("  {text}"),
                BoardEvent::SearchWavefront { .. } => waves += 1,
                _ => {}
            }
        });
    }
    let s = session.summary();
    eprintln!("routed in {:.2?}, {waves} wavefronts", t1.elapsed());
    println!("{}", serde_json::to_string_pretty(s).unwrap());
}
