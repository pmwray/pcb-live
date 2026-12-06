//! The Web Worker the web viewer starts for its slow jobs. Trunk builds it
//! next to the page (`data-type="worker"` in pcb-viewer's `index.html`).
//! There is nothing to run natively: the desktop viewer uses threads.

#[cfg(target_arch = "wasm32")]
fn main() {
    pcb_worker::web::serve();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("pcb-worker only runs as a Web Worker inside the web viewer");
}
