//! Native-only driving: the pause/step loop and a worker thread.

use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::Receiver;
use pcb_core::{BoardEvent, BoardSnapshot};

use crate::config::RouteConfig;
use crate::control::RouterControl;
use crate::session::{RouteSession, RouteSummary, RouterObserver};

/// Run `session` to the end under `control`: while paused with no step
/// budget the loop yields; a cancel ends the run early (SPEC 9.3).
pub fn run(session: &mut RouteSession, control: &RouterControl, obs: &mut dyn RouterObserver) -> RouteSummary {
    while !session.is_finished() {
        if control.is_cancelled() {
            session.cancel(obs);
            break;
        }
        if !control.may_advance() {
            std::thread::yield_now();
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let adv = session.advance(control.wavefront_interval(), obs);
        control.consume(&adv);
    }
    session.summary().clone()
}

/// A router running on its own thread. Dropping the handle cancels it.
pub struct RouterHandle {
    pub control: RouterControl,
    pub events: Receiver<BoardEvent>,
    thread: Option<JoinHandle<RouteSummary>>,
}

impl RouterHandle {
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Wait for the run to end (the caller must keep draining `events`
    /// meanwhile, or use a channel big enough for the whole run).
    pub fn join(mut self) -> Option<RouteSummary> {
        self.thread.take().and_then(|t| t.join().ok())
    }
}

impl Drop for RouterHandle {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

/// Route `board` on a worker thread. Events arrive on a channel holding at
/// most `capacity` of them: the router waits while it is full, so a slow
/// consumer paces the router and a pause takes effect within `capacity`
/// events. `wake` is called after each event, e.g. to request a repaint.
pub fn spawn_router(
    board: BoardSnapshot,
    config: RouteConfig,
    control: RouterControl,
    capacity: usize,
    wake: impl Fn() + Send + 'static,
) -> RouterHandle {
    let (tx, rx) = crossbeam_channel::bounded(capacity.max(1));
    let c = control.clone();
    let thread = std::thread::Builder::new()
        .name("pcb-router".into())
        .spawn(move || {
            let mut session = RouteSession::new(&board, config);
            let cancel = c.clone();
            let mut obs = |e: BoardEvent| {
                if tx.send(e).is_err() {
                    cancel.cancel();
                } else {
                    wake();
                }
            };
            run(&mut session, &c, &mut obs)
        })
        .expect("spawn the router thread");
    RouterHandle { control, events: rx, thread: Some(thread) }
}
