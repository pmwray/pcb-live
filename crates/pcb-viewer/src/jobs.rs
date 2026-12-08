//! Slow jobs off the UI thread, one API for both builds (SPEC 9.6): the
//! desktop runs them on threads; the web posts them to Web Workers running
//! `pcb-worker`. Nothing here blocks a frame.

use pcb_core::zonefill::FillConfig;
use pcb_core::{BoardEvent, BoardSnapshot, DrcMarker, Zone};
use pcb_router::{RouteConfig, RouterControl};

/// What a [`Task`] has to say this frame.
pub enum Poll<T> {
    Pending,
    Ready(T),
    Failed(String),
}

/// A one-shot job: a DRC run, a zone fill, a parse or a file read.
pub struct Task<T> {
    #[cfg(not(target_arch = "wasm32"))]
    rx: std::sync::mpsc::Receiver<T>,
    #[cfg(target_arch = "wasm32")]
    inner: web::TaskInner<T>,
}

impl<T> Task<T> {
    pub fn poll(&mut self) -> Poll<T> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use std::sync::mpsc::TryRecvError;
            match self.rx.try_recv() {
                Ok(v) => Poll::Ready(v),
                Err(TryRecvError::Empty) => Poll::Pending,
                Err(TryRecvError::Disconnected) => Poll::Failed("the job stopped".into()),
            }
        }
        #[cfg(target_arch = "wasm32")]
        self.inner.poll()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn on_thread<T: Send + 'static>(ctx: Option<egui::Context>, f: impl FnOnce() -> T + Send + 'static) -> Task<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
        if let Some(c) = ctx {
            c.request_repaint();
        }
    });
    Task { rx }
}

#[cfg(not(target_arch = "wasm32"))]
fn ready<T>(v: T) -> Task<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = tx.send(v);
    Task { rx }
}

/// Check `board` against the rules.
pub fn drc(board: BoardSnapshot, config: RouteConfig, ctx: Option<egui::Context>) -> Task<Vec<DrcMarker>> {
    #[cfg(not(target_arch = "wasm32"))]
    return on_thread(ctx, move || pcb_router::drc::check_board(&board, &config));
    #[cfg(target_arch = "wasm32")]
    web::task(ctx, |job| pcb_worker::Request::Drc { job, board, config }, |r| match r {
        pcb_worker::Response::Drc { markers, .. } => Some(markers),
        _ => None,
    })
}

/// Pour `board`'s zones again.
pub fn fill(board: BoardSnapshot, config: FillConfig, ctx: Option<egui::Context>) -> Task<Vec<Zone>> {
    #[cfg(not(target_arch = "wasm32"))]
    return on_thread(ctx, move || pcb_core::zonefill::refill(&board, &config));
    #[cfg(target_arch = "wasm32")]
    web::task(ctx, |job| pcb_worker::Request::Fill { job, board, config }, |r| match r {
        pcb_worker::Response::Filled { zones, .. } => Some(zones),
        _ => None,
    })
}

/// Read a `.kicad_pcb` file's text; `name` becomes the board's name.
pub fn parse(name: String, text: String, ctx: Option<egui::Context>) -> Task<Result<BoardSnapshot, String>> {
    #[cfg(not(target_arch = "wasm32"))]
    return on_thread(ctx, move || pcb_core::parse_kicad_pcb(&text, &name).map_err(|e| e.to_string()));
    #[cfg(target_arch = "wasm32")]
    web::task(ctx, |job| pcb_worker::Request::Parse { job, name, text }, |r| match r {
        pcb_worker::Response::Parsed { board, .. } => Some(board),
        _ => None,
    })
}

/// Placement proposals (SPEC 14.9).
pub fn propose(
    board: BoardSnapshot,
    request: pcb_core::placement::propose::ProposeRequest,
    ctx: Option<egui::Context>,
) -> Task<Vec<pcb_core::placement::propose::PartProposal>> {
    #[cfg(not(target_arch = "wasm32"))]
    return on_thread(ctx, move || pcb_core::placement::propose::run(&board, &request));
    #[cfg(target_arch = "wasm32")]
    web::task(ctx, |job| pcb_worker::Request::Propose { job, board, request }, |r| match r {
        pcb_worker::Response::Proposed { proposals, .. } => Some(proposals),
        _ => None,
    })
}

/// A board file the user opened: its name (no extension) and its text.
pub struct OpenedFile {
    pub name: String,
    pub text: String,
}

impl OpenedFile {
    /// From a file name and its bytes, which must be UTF-8 text.
    pub fn from_bytes(file_name: &str, bytes: &[u8]) -> Result<Self, String> {
        let text = String::from_utf8(bytes.to_vec()).map_err(|_| format!("{file_name} is not a text file"))?;
        let name = file_name.strip_suffix(".kicad_pcb").unwrap_or(file_name).to_string();
        Ok(Self { name, text })
    }
}

/// A file being opened: `None` once the user closed the dialog.
pub type Opening = Task<Option<Result<OpenedFile, String>>>;

/// Read the board file at `path`, on a thread.
#[cfg(not(target_arch = "wasm32"))]
pub fn read_path(path: std::path::PathBuf, ctx: Option<egui::Context>) -> Opening {
    on_thread(ctx, move || Some(read_now(&path)))
}

#[cfg(not(target_arch = "wasm32"))]
fn read_now(path: &std::path::Path) -> Result<OpenedFile, String> {
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    OpenedFile::from_bytes(&file_name, &bytes)
}

/// Read a file dropped on the window (on a thread, or asynchronously on
/// the web).
pub fn read_dropped(f: egui::DroppedFileHandle, ctx: Option<egui::Context>) -> Opening {
    let file_name = f.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    #[cfg(not(target_arch = "wasm32"))]
    return on_thread(ctx, move || Some(f.bytes().and_then(|b| OpenedFile::from_bytes(&file_name, &b))));
    #[cfg(target_arch = "wasm32")]
    web::later(ctx, async move { Some(f.bytes_async().await.and_then(|b| OpenedFile::from_bytes(&file_name, &b))) })
}

/// Ask for a `.kicad_pcb` file. The desktop's dialog is modal, as file
/// dialogs are; the file is then read on a thread. The web's answers later.
pub fn pick_board(ctx: Option<egui::Context>) -> Opening {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let picked = rfd::FileDialog::new().add_filter("KiCad PCB", &["kicad_pcb"]).set_title("Open a KiCad board").pick_file();
        match picked {
            Some(path) => read_path(path, ctx),
            None => ready(None),
        }
    }
    #[cfg(target_arch = "wasm32")]
    web::pick(ctx, rfd::AsyncFileDialog::new().add_filter("KiCad PCB", &["kicad_pcb"]).set_title("Open a KiCad board"))
}

/// A file's name and bytes, or `None` once the dialog closed.
pub type Picked = Task<Option<Result<(String, Vec<u8>), String>>>;

/// Ask for a file of one kind and read its bytes (a datasheet, a sidecar).
pub fn pick_file(ctx: Option<egui::Context>, kind: &str, extensions: &[&str], title: &str) -> Picked {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let picked = rfd::FileDialog::new().add_filter(kind, extensions).set_title(title).pick_file();
        match picked {
            Some(path) => on_thread(ctx, move || {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                Some(std::fs::read(&path).map(|b| (name, b)).map_err(|e| format!("{}: {e}", path.display())))
            }),
            None => ready(None),
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let dialog = rfd::AsyncFileDialog::new().add_filter(kind, extensions).set_title(title);
        web::later(ctx, async move {
            let h = dialog.pick_file().await?;
            Some(Ok((h.file_name(), h.read().await)))
        })
    }
}

/// A dropped file's name and bytes.
pub fn read_dropped_bytes(f: egui::DroppedFileHandle, ctx: Option<egui::Context>) -> Picked {
    let name = f.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    #[cfg(not(target_arch = "wasm32"))]
    return on_thread(ctx, move || Some(f.bytes().map(|b| (name, b.to_vec()))));
    #[cfg(target_arch = "wasm32")]
    web::later(ctx, async move { Some(f.bytes_async().await.map(|b| (name, b))) })
}

/// Save text as a file: the desktop asks where; the web downloads it.
/// `Ok(None)` when the dialog closed.
pub fn save_text(ctx: Option<egui::Context>, name: String, text: String) -> Task<Result<Option<String>, String>> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let picked = rfd::FileDialog::new().set_file_name(&name).set_title("Export part tables").save_file();
        match picked {
            Some(path) => on_thread(ctx, move || std::fs::write(&path, text).map(|_| Some(path.display().to_string())).map_err(|e| e.to_string())),
            None => ready(Ok(None)),
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let r = crate::rules::web_download(&name, &text).map(|_| Some(name));
        web::later(ctx, async move { r })
    }
}

/// The router on a thread (desktop) or in a worker (web). Dropping it stops
/// the run; its queued events are dropped.
pub struct RouteJob {
    #[cfg(not(target_arch = "wasm32"))]
    handle: pcb_router::RouterHandle,
    #[cfg(target_arch = "wasm32")]
    web: web::WebRoute,
}

impl RouteJob {
    /// Route `board` under `control`, the viewer's pause and step state.
    pub fn start(board: BoardSnapshot, config: RouteConfig, control: &RouterControl, ctx: Option<egui::Context>) -> Result<Self, String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let handle = pcb_router::spawn_router(board, config, control.clone(), 16, move || {
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            });
            Ok(Self { handle })
        }
        #[cfg(target_arch = "wasm32")]
        Ok(Self { web: web::WebRoute::start(board, config, control, ctx)? })
    }

    pub fn try_recv(&mut self) -> Option<BoardEvent> {
        #[cfg(not(target_arch = "wasm32"))]
        return self.handle.events.try_recv().ok();
        #[cfg(target_arch = "wasm32")]
        self.web.try_recv()
    }

    /// The run is over and every event has been taken.
    pub fn is_finished(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.handle.is_finished() && self.handle.events.is_empty();
        #[cfg(target_arch = "wasm32")]
        self.web.is_finished()
    }

    /// Pass on what changed in `control`, what was taken and the playback
    /// `rate` (events per second). The desktop shares `control` with its
    /// thread and paces it with a bounded channel: nothing to do there.
    pub fn sync(&mut self, control: &RouterControl, rate: f64) {
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (control, rate);
        #[cfg(target_arch = "wasm32")]
        self.web.sync(control, rate);
    }

    /// Why the run stopped short, if its worker failed.
    pub fn failure(&self) -> Option<String> {
        #[cfg(not(target_arch = "wasm32"))]
        return None;
        #[cfg(target_arch = "wasm32")]
        self.web.failure()
    }
}

#[cfg(target_arch = "wasm32")]
mod web {
    //! Two Web Workers, started on first use: one routes, one runs tasks,
    //! so a DRC never waits for a route. Responses are matched to jobs by
    //! id; a job dropped before its answer leaves no trace.

    use std::cell::{Cell, RefCell};
    use std::collections::hash_map::Entry as MapEntry;
    use std::collections::{HashMap, VecDeque};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pcb_core::{BoardEvent, BoardSnapshot};
    use pcb_router::{RouteConfig, RouterControl};
    use pcb_worker::{decode, encode, ControlDelta, JobId, Request, Response};
    use wasm_bindgen::prelude::*;
    use wasm_bindgen::JsCast;
    use web_sys::{ErrorEvent, MessageEvent, Worker};

    use super::{OpenedFile, Opening, Poll, Task};

    /// The worker script Trunk writes next to the page.
    pub const WORKER_URL: &str = "./pcb-worker_loader.js";

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Kind {
        Route,
        Tasks,
    }

    struct Entry {
        /// Takes a response for this job; `true` when the job is over.
        on_response: Box<dyn FnMut(Response) -> bool>,
        on_fail: Box<dyn FnMut(String)>,
    }

    struct Slot {
        worker: Worker,
        /// Messages held until the worker says it is listening.
        waiting: Option<Vec<String>>,
        _onmessage: Closure<dyn FnMut(MessageEvent)>,
        _onerror: Closure<dyn FnMut(ErrorEvent)>,
    }

    thread_local! {
        static WORKERS: RefCell<HashMap<Kind, Slot>> = RefCell::new(HashMap::new());
        static JOBS: RefCell<HashMap<JobId, (Kind, Entry)>> = RefCell::new(HashMap::new());
        static NEXT: Cell<JobId> = const { Cell::new(1) };
        static CTX: RefCell<Option<egui::Context>> = const { RefCell::new(None) };
    }

    fn repaint() {
        CTX.with(|c| {
            if let Some(c) = c.borrow().as_ref() {
                c.request_repaint();
            }
        });
    }

    fn on_message(kind: Kind, text: String) {
        let r = match decode::<Response>(&text) {
            Ok(r) => r,
            Err(e) => {
                web_sys::console::error_1(&format!("pcb-worker sent a bad message: {e}").into());
                return;
            }
        };
        let Some(job) = r.job() else {
            match r {
                Response::Ready => flush(kind),
                Response::Error { message } => web_sys::console::error_1(&format!("pcb-worker: {message}").into()),
                _ => {}
            }
            return;
        };
        // Take the entry out while it runs, so it may start other jobs.
        let entry = JOBS.with(|j| j.borrow_mut().remove(&job));
        if let Some((kind, mut e)) = entry {
            if !(e.on_response)(r) {
                JOBS.with(|j| j.borrow_mut().insert(job, (kind, e)));
            }
        }
        repaint();
    }

    /// A worker died (a load error or a panic): fail its jobs, and start a
    /// fresh worker next time.
    fn on_error(kind: Kind, message: String) {
        web_sys::console::error_1(&format!("pcb-worker failed: {message}").into());
        WORKERS.with(|w| w.borrow_mut().remove(&kind));
        let dead: Vec<Entry> = JOBS.with(|j| {
            let mut j = j.borrow_mut();
            let ids: Vec<JobId> = j.iter().filter(|(_, (k, _))| *k == kind).map(|(id, _)| *id).collect();
            ids.into_iter().filter_map(|id| j.remove(&id)).map(|(_, e)| e).collect()
        });
        for mut e in dead {
            (e.on_fail)(format!("the web worker failed: {message}"));
        }
        repaint();
    }

    fn spawn(kind: Kind) -> Result<Slot, String> {
        let worker = Worker::new(WORKER_URL).map_err(|e| format!("cannot start the web worker: {e:?}"))?;
        let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            if let Some(text) = e.data().as_string() {
                on_message(kind, text);
            }
        });
        let onerror = Closure::<dyn FnMut(ErrorEvent)>::new(move |e: ErrorEvent| {
            e.prevent_default();
            on_error(kind, e.message());
        });
        worker.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        worker.set_onerror(Some(onerror.as_ref().unchecked_ref()));
        Ok(Slot { worker, waiting: Some(Vec::new()), _onmessage: onmessage, _onerror: onerror })
    }

    /// The worker is listening: send what was held for it.
    fn flush(kind: Kind) {
        WORKERS.with(|w| {
            if let Some(slot) = w.borrow_mut().get_mut(&kind) {
                for text in slot.waiting.take().unwrap_or_default() {
                    let _ = slot.worker.post_message(&JsValue::from_str(&text));
                }
            }
        });
    }

    fn post(kind: Kind, req: &Request) -> Result<(), String> {
        WORKERS.with(|w| {
            let mut w = w.borrow_mut();
            let slot = match w.entry(kind) {
                MapEntry::Occupied(o) => o.into_mut(),
                MapEntry::Vacant(v) => v.insert(spawn(kind)?),
            };
            let text = encode(req);
            match slot.waiting.as_mut() {
                Some(held) => {
                    held.push(text);
                    Ok(())
                }
                None => slot.worker.post_message(&JsValue::from_str(&text)).map_err(|e| format!("cannot reach the web worker: {e:?}")),
            }
        })
    }

    fn next_job(ctx: Option<egui::Context>) -> JobId {
        if ctx.is_some() {
            CTX.with(|c| *c.borrow_mut() = ctx);
        }
        let id = NEXT.get();
        NEXT.set(id + 1);
        id
    }

    type Shared<T> = Rc<RefCell<Option<Result<T, String>>>>;

    pub struct TaskInner<T> {
        job: Option<JobId>,
        slot: Shared<T>,
    }

    impl<T> TaskInner<T> {
        pub fn poll(&mut self) -> Poll<T> {
            match self.slot.borrow_mut().take() {
                None => Poll::Pending,
                Some(Ok(v)) => {
                    self.job = None;
                    Poll::Ready(v)
                }
                Some(Err(e)) => {
                    self.job = None;
                    Poll::Failed(e)
                }
            }
        }
    }

    impl<T> Drop for TaskInner<T> {
        fn drop(&mut self) {
            if let Some(job) = self.job.take() {
                if let Some((kind, _)) = JOBS.with(|j| j.borrow_mut().remove(&job)) {
                    let _ = post(kind, &Request::Drop { job });
                }
            }
        }
    }

    pub fn task<T: 'static>(
        ctx: Option<egui::Context>,
        request: impl FnOnce(JobId) -> Request,
        mut take: impl FnMut(Response) -> Option<T> + 'static,
    ) -> Task<T> {
        let job = next_job(ctx);
        let slot: Shared<T> = Rc::new(RefCell::new(None));
        let (s1, s2) = (slot.clone(), slot.clone());
        let entry = Entry {
            on_response: Box::new(move |r| match take(r) {
                Some(v) => {
                    *s1.borrow_mut() = Some(Ok(v));
                    true
                }
                None => false,
            }),
            on_fail: Box::new(move |e| *s2.borrow_mut() = Some(Err(e))),
        };
        JOBS.with(|j| j.borrow_mut().insert(job, (Kind::Tasks, entry)));
        if let Err(e) = post(Kind::Tasks, &request(job)) {
            JOBS.with(|j| j.borrow_mut().remove(&job));
            *slot.borrow_mut() = Some(Err(e));
        }
        Task { inner: TaskInner { job: Some(job), slot } }
    }

    /// A task that is the result of a future run on the page.
    pub fn later<T: 'static>(ctx: Option<egui::Context>, f: impl std::future::Future<Output = T> + 'static) -> Task<T> {
        let slot: Shared<T> = Rc::new(RefCell::new(None));
        let s = slot.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let v = f.await;
            *s.borrow_mut() = Some(Ok(v));
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        Task { inner: TaskInner { job: None, slot } }
    }

    /// The browser's file picker; answers when the user has chosen.
    pub fn pick(ctx: Option<egui::Context>, dialog: rfd::AsyncFileDialog) -> Opening {
        later(ctx, async move {
            let h = dialog.pick_file().await?;
            let bytes = h.read().await;
            Some(OpenedFile::from_bytes(&h.file_name(), &bytes))
        })
    }

    #[derive(Default)]
    struct Inbox {
        events: VecDeque<BoardEvent>,
        done: bool,
        failed: Option<String>,
    }

    /// What the worker was last told.
    struct Sent {
        paused: bool,
        interval: usize,
        cancelled: bool,
        window: usize,
    }

    pub struct WebRoute {
        job: JobId,
        inbox: Rc<RefCell<Inbox>>,
        sent: Sent,
        /// Events taken since the last acknowledgement.
        taken: usize,
    }

    impl WebRoute {
        pub fn start(board: BoardSnapshot, config: RouteConfig, control: &RouterControl, ctx: Option<egui::Context>) -> Result<Self, String> {
            let job = next_job(ctx);
            let inbox = Rc::new(RefCell::new(Inbox::default()));
            let (i1, i2) = (inbox.clone(), inbox.clone());
            let entry = Entry {
                on_response: Box::new(move |r| match r {
                    Response::Events { events, .. } => {
                        i1.borrow_mut().events.extend(events);
                        false
                    }
                    Response::RouteDone { .. } => {
                        i1.borrow_mut().done = true;
                        true
                    }
                    _ => false,
                }),
                on_fail: Box::new(move |e| i2.borrow_mut().failed = Some(e)),
            };
            let sent = Sent {
                paused: control.is_paused(),
                interval: control.wavefront_interval(),
                cancelled: control.is_cancelled(),
                window: pcb_worker::MIN_WINDOW,
            };
            let delta = ControlDelta {
                paused: Some(sent.paused),
                step_nets: take_steps(&control.step_nets_remaining),
                step_wavefronts: take_steps(&control.step_wavefronts_remaining),
                wavefront_interval: Some(sent.interval),
                cancel: sent.cancelled,
            };
            JOBS.with(|j| j.borrow_mut().insert(job, (Kind::Route, entry)));
            if let Err(e) = post(Kind::Route, &Request::Route { job, board, config, control: delta, window: sent.window }) {
                JOBS.with(|j| j.borrow_mut().remove(&job));
                return Err(e);
            }
            Ok(Self { job, inbox, sent, taken: 0 })
        }

        pub fn try_recv(&mut self) -> Option<BoardEvent> {
            let e = self.inbox.borrow_mut().events.pop_front();
            if e.is_some() {
                self.taken += 1;
            }
            e
        }

        pub fn is_finished(&self) -> bool {
            let i = self.inbox.borrow();
            (i.done || i.failed.is_some()) && i.events.is_empty()
        }

        pub fn failure(&self) -> Option<String> {
            self.inbox.borrow().failed.clone()
        }

        /// `rate`: the viewer's playback speed in events per second.
        pub fn sync(&mut self, control: &RouterControl, rate: f64) {
            if self.inbox.borrow().done {
                return;
            }
            let window = window_for(rate);
            let paused = control.is_paused();
            let interval = control.wavefront_interval();
            let cancelled = control.is_cancelled();
            let delta = ControlDelta {
                paused: (paused != self.sent.paused).then_some(paused),
                step_nets: take_steps(&control.step_nets_remaining),
                step_wavefronts: take_steps(&control.step_wavefronts_remaining),
                wavefront_interval: (interval != self.sent.interval).then_some(interval),
                cancel: cancelled && !self.sent.cancelled,
            };
            let window_changed = window != self.sent.window;
            self.sent = Sent { paused, interval, cancelled, window };
            if !delta.is_empty() {
                let _ = post(Kind::Route, &Request::Control { job: self.job, delta });
            }
            if self.taken > 0 || window_changed {
                let _ = post(Kind::Route, &Request::Ack { job: self.job, events: self.taken, window });
                self.taken = 0;
            }
        }
    }

    impl Drop for WebRoute {
        fn drop(&mut self) {
            if JOBS.with(|j| j.borrow_mut().remove(&self.job)).is_some() {
                let _ = post(Kind::Route, &Request::Drop { job: self.job });
            }
        }
    }

    /// About 0.1 s of playback in flight: at normal speeds a pause shows as
    /// quickly as on the desktop, and fast playback is never starved.
    fn window_for(rate: f64) -> usize {
        ((rate * 0.1) as usize).clamp(pcb_worker::MIN_WINDOW, 4096)
    }

    /// The steps asked for since the last message: the worker counts them
    /// down from here.
    fn take_steps(a: &AtomicUsize) -> usize {
        a.swap(0, Ordering::AcqRel)
    }
}
