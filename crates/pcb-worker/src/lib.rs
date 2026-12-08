//! The web viewer's slow jobs behind a message protocol (SPEC 9.6).
//!
//! The desktop viewer routes, checks and fills on threads. A browser page
//! has one thread, so the web viewer posts [`Request`]s to a Web Worker that
//! runs an [`Engine`] and posts [`Response`]s back. The engine is plain Rust
//! with no browser code, so it is tested natively; `web` is the thin glue.
//!
//! A route runs in small steps between messages, so pause, step and cancel
//! arrive while it runs. It keeps at most a *window* of events the viewer
//! has not acknowledged in flight, like the desktop's bounded channel, so a
//! slow page paces the router and a pause shows quickly. The viewer sizes
//! the window to its playback speed.

use std::collections::VecDeque;

use pcb_core::placement::propose::{self, PartProposal, ProposeRequest};
use pcb_core::zonefill::{self, FillConfig};
use pcb_core::{parse_kicad_pcb, BoardEvent, BoardSnapshot, DrcMarker, Zone};
use pcb_router::{RouteConfig, RouteSession, RouterControl};
use serde::{Deserialize, Serialize};

#[cfg(target_arch = "wasm32")]
pub mod web;

/// Names one job, chosen by the viewer.
pub type JobId = u64;

/// The smallest window: events a route may have in flight before the
/// viewer acknowledges them (the desktop's channel holds 16).
pub const MIN_WINDOW: usize = 16;

/// Changes to a route's pause and step state since the last message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ControlDelta {
    pub paused: Option<bool>,
    pub step_nets: usize,
    pub step_wavefronts: usize,
    pub wavefront_interval: Option<usize>,
    pub cancel: bool,
}

impl ControlDelta {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn apply(&self, c: &RouterControl) {
        if let Some(p) = self.paused {
            c.set_paused(p);
        }
        for _ in 0..self.step_nets {
            c.step_net();
        }
        for _ in 0..self.step_wavefronts {
            c.step_wavefront();
        }
        if let Some(n) = self.wavefront_interval {
            c.set_wavefront_interval(n);
        }
        if self.cancel {
            c.cancel();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum Request {
    /// Route `board`; replaces any route still running.
    Route {
        job: JobId,
        board: BoardSnapshot,
        config: RouteConfig,
        control: ControlDelta,
        /// Events it may have in flight (at least [`MIN_WINDOW`]).
        window: usize,
    },
    Control {
        job: JobId,
        delta: ControlDelta,
    },
    /// The viewer has taken `events` more events of `job`, and now wants
    /// at most `window` in flight.
    Ack {
        job: JobId,
        events: usize,
        window: usize,
    },
    /// Forget `job`: stop it and send nothing more for it.
    Drop {
        job: JobId,
    },
    Drc {
        job: JobId,
        board: BoardSnapshot,
        config: RouteConfig,
    },
    Fill {
        job: JobId,
        board: BoardSnapshot,
        config: FillConfig,
    },
    Parse {
        job: JobId,
        name: String,
        text: String,
    },
    /// Placement proposals (SPEC 14.9).
    Propose {
        job: JobId,
        board: BoardSnapshot,
        request: ProposeRequest,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum Response {
    Events {
        job: JobId,
        events: Vec<BoardEvent>,
    },
    /// The route is over; every event of it was sent before this.
    RouteDone {
        job: JobId,
    },
    Drc {
        job: JobId,
        markers: Vec<DrcMarker>,
    },
    Filled {
        job: JobId,
        zones: Vec<Zone>,
    },
    Parsed {
        job: JobId,
        board: Result<BoardSnapshot, String>,
    },
    Proposed {
        job: JobId,
        proposals: Vec<PartProposal>,
    },
    /// A request the worker could not read.
    Error {
        message: String,
    },
    /// The worker is listening. A message posted to a worker before its
    /// wasm has loaded is lost, so the viewer waits for this.
    Ready,
}

impl Response {
    pub fn job(&self) -> Option<JobId> {
        match self {
            Response::Events { job, .. }
            | Response::RouteDone { job }
            | Response::Drc { job, .. }
            | Response::Filled { job, .. }
            | Response::Parsed { job, .. }
            | Response::Proposed { job, .. } => Some(*job),
            Response::Error { .. } | Response::Ready => None,
        }
    }
}

struct RouteRun {
    job: JobId,
    session: RouteSession,
    control: RouterControl,
    /// Events sent and not yet acknowledged.
    outstanding: usize,
    window: usize,
}

/// One worker's jobs: at most one route, and one-shot tasks in order.
#[derive(Default)]
pub struct Engine {
    route: Option<RouteRun>,
    tasks: VecDeque<Request>,
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn handle(&mut self, req: Request) {
        match req {
            Request::Route {
                job,
                board,
                config,
                control: delta,
                window,
            } => {
                let control = RouterControl::new();
                delta.apply(&control);
                self.route = Some(RouteRun {
                    job,
                    session: RouteSession::new(&board, config),
                    control,
                    outstanding: 0,
                    window: window.max(MIN_WINDOW),
                });
            }
            Request::Control { job, delta } => {
                if let Some(r) = self.route.as_ref().filter(|r| r.job == job) {
                    delta.apply(&r.control);
                }
            }
            Request::Ack { job, events, window } => {
                if let Some(r) = self.route.as_mut().filter(|r| r.job == job) {
                    r.outstanding = r.outstanding.saturating_sub(events);
                    r.window = window.max(MIN_WINDOW);
                }
            }
            Request::Drop { job } => {
                if self.route.as_ref().is_some_and(|r| r.job == job) {
                    self.route = None;
                }
                self.tasks.retain(|t| task_job(t) != Some(job));
            }
            task => self.tasks.push_back(task),
        }
    }

    /// Whether [`Engine::work`] would do anything now.
    pub fn has_work(&self) -> bool {
        !self.tasks.is_empty()
            || self.route.as_ref().is_some_and(|r| {
                r.session.is_finished()
                    || r.control.is_cancelled()
                    || (r.control.may_advance() && r.outstanding < r.window)
            })
    }

    /// Work while `more_time()` says so, then return what to post. A task
    /// runs whole; a route takes one step at a time.
    pub fn work(&mut self, mut more_time: impl FnMut() -> bool) -> Vec<Response> {
        let mut out = Vec::new();
        let mut events = Vec::new();
        while more_time() {
            if let Some(task) = self.tasks.pop_front() {
                out.extend(run_task(task));
                continue;
            }
            let Some(r) = self.route.as_mut() else { break };
            let room = r.outstanding + events.len() < r.window;
            let mut obs = |e: BoardEvent| events.push(e);
            if r.control.is_cancelled() {
                r.session.cancel(&mut obs);
            } else if r.session.is_finished() {
                // Falls through to RouteDone below.
            } else if r.control.may_advance() && room {
                let adv = r.session.advance(r.control.wavefront_interval(), &mut obs);
                r.control.consume(&adv);
            } else {
                break;
            }
            if r.session.is_finished() {
                let job = r.job;
                if !events.is_empty() {
                    out.push(Response::Events {
                        job,
                        events: std::mem::take(&mut events),
                    });
                }
                out.push(Response::RouteDone { job });
                self.route = None;
            }
        }
        if let Some(r) = self.route.as_mut() {
            if !events.is_empty() {
                r.outstanding += events.len();
                out.push(Response::Events { job: r.job, events });
            }
        }
        out
    }
}

fn task_job(t: &Request) -> Option<JobId> {
    match t {
        Request::Drc { job, .. } | Request::Fill { job, .. } | Request::Parse { job, .. } | Request::Propose { job, .. } => {
            Some(*job)
        }
        _ => None,
    }
}

fn run_task(task: Request) -> Option<Response> {
    Some(match task {
        Request::Drc { job, board, config } => Response::Drc {
            job,
            markers: pcb_router::drc::check_board(&board, &config),
        },
        Request::Fill { job, board, config } => Response::Filled {
            job,
            zones: zonefill::refill(&board, &config),
        },
        Request::Parse { job, name, text } => Response::Parsed {
            job,
            board: parse_kicad_pcb(&text, &name).map_err(|e| e.to_string()),
        },
        Request::Propose { job, board, request } => Response::Proposed {
            job,
            proposals: propose::run(&board, &request),
        },
        _ => return None,
    })
}

/// A request or response as one message: JSON text.
pub fn encode<T: Serialize>(msg: &T) -> String {
    serde_json::to_string(msg).expect("worker messages serialize")
}

pub fn decode<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T, String> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}
