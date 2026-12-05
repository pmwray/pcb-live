//! Print a board's zones and its open nets, with and without the zones:
//! `cargo run -p pcb-core --release --example ratsnest_file -- board.kicad_pcb`

use pcb_core::ratsnest::island_counts;

fn main() {
    let path = std::env::args().nth(1).expect("usage: ratsnest_file <board.kicad_pcb>");
    let board = pcb_core::kicad::parse_kicad_pcb_file(std::path::Path::new(&path)).expect("parse");
    for z in board.zones.values() {
        let net = board.net_name(z.net_id).unwrap_or("");
        let verts: usize = z.filled.iter().map(Vec::len).sum();
        println!(
            "zone {:?} net {net:?} {:?}: {} fill areas, {verts} vertices{}",
            z.name,
            z.layer,
            z.filled.len(),
            z.keepout.map(|k| format!(", keep-out {k:?}")).unwrap_or_default()
        );
    }
    let mut bare = board.clone();
    bare.zones.clear();
    let t = std::time::Instant::now();
    let with = island_counts(&board);
    let took = t.elapsed();
    let without = island_counts(&bare);
    let mut open = 0;
    for (net, n) in &with {
        let before = without.get(net).copied().unwrap_or(0);
        if *n > 1 || before != *n {
            println!("{:>30}: {before} islands without zones, {n} with", board.net_name(*net).unwrap_or("?"));
        }
        open += usize::from(*n > 1);
    }
    println!("{open} nets open with zones (ratsnest with zones took {took:?})");
}
