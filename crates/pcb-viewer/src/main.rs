//! pcb-live viewer entry points: a native window, or the `pcb_viewer_canvas`
//! element when built for wasm32 with Trunk.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// `pcb-viewer [--connect ws://host:port | board.kicad_pcb]`: with
/// `--connect`, the viewer connects to that bridge on start instead of
/// running the demo (the KiCad plugin starts it this way); with a board
/// file, it opens that board.
#[cfg(not(target_arch = "wasm32"))]
fn main() -> eframe::Result {
    let mut args = std::env::args().skip(1);
    let mut connect = None;
    let mut file: Option<std::path::PathBuf> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--connect" => connect = args.next(),
            "--help" | "-h" => {
                println!("usage: pcb-viewer [--connect ws://127.0.0.1:9420 | board.kicad_pcb]");
                return Ok(());
            }
            other if other.ends_with(".kicad_pcb") && file.is_none() => file = Some(other.into()),
            other => eprintln!("pcb-viewer: ignoring unknown argument {other}"),
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("pcb-live")
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "pcb-live",
        options,
        Box::new(move |cc| {
            Ok(Box::new(match (&connect, &file) {
                (None, Some(path)) => pcb_viewer::PcbLiveApp::with_file(cc, path),
                _ => pcb_viewer::PcbLiveApp::with_connect(cc, connect),
            }))
        }),
    )
}

#[cfg(target_arch = "wasm32")]
fn main() {
    use eframe::wasm_bindgen::JsCast as _;

    wasm_bindgen_futures::spawn_local(async {
        let Some(canvas) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("pcb_viewer_canvas"))
            .and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok())
        else {
            return;
        };
        let _ = eframe::WebRunner::new()
            .start(
                canvas,
                eframe::WebOptions::default(),
                Box::new(|cc| Ok(Box::new(pcb_viewer::PcbLiveApp::new(cc)))),
            )
            .await;
    });
}
