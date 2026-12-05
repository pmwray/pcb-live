//! The authoritative event log (SPEC 6.1): one `BoardHistory`, a seq per
//! event, and a broadcast of every new frame to the WebSocket clients.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use pcb_core::{BoardEvent, BoardHistory, BoardSnapshot, EventEnvelope, EventSource, RouterStatus, WsServerMessage};
use tokio::sync::broadcast;

/// One serialized `WsServerMessage`. Events carry their seq, so a client
/// that fell behind can skip what it already has; other frames
/// (`RouterState`) have none and are always sent.
#[derive(Debug, Clone)]
pub struct Frame {
    pub seq: Option<u64>,
    pub json: Arc<str>,
}

/// What a newly connected client is sent before going live.
pub struct Replay {
    /// Frames from the latest `BoardLoaded` up to `latest_seq`.
    pub frames: Vec<Frame>,
    pub latest_seq: u64,
    /// The router state, sent after `ReplayComplete`.
    pub router: RouterStatus,
    /// Live frames after `latest_seq`.
    pub live: broadcast::Receiver<Frame>,
}

pub struct Hub {
    history: Mutex<BoardHistory>,
    router: Mutex<RouterStatus>,
    tx: broadcast::Sender<Frame>,
}

/// Broadcast buffer, in frames. A client further behind than this catches
/// up from the history instead (see `catch_up`).
const BROADCAST_CAPACITY: usize = 4096;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn event_frame(env: &EventEnvelope) -> Frame {
    let json = serde_json::to_string(&WsServerMessage::Event(env.clone())).expect("events serialize");
    Frame { seq: Some(env.seq), json: json.into() }
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self { history: Mutex::new(BoardHistory::new()), router: Mutex::new(RouterStatus::default()), tx }
    }

    fn lock(&self) -> MutexGuard<'_, BoardHistory> {
        // A panic while holding the lock leaves the history consistent
        // (append is all-or-nothing), so keep going.
        self.history.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Give `event` the next seq, record it and broadcast it.
    pub fn publish(&self, source: EventSource, event: BoardEvent) -> EventEnvelope {
        let mut h = self.lock();
        let env = h.publish(source, event, now_ms());
        // Sent under the lock, so broadcast order is seq order. No
        // receivers is fine.
        let _ = self.tx.send(event_frame(&env));
        env
    }

    pub fn latest_seq(&self) -> u64 {
        self.lock().latest_seq()
    }

    /// The board as of the latest event.
    pub fn head_board(&self) -> BoardSnapshot {
        self.lock().head().board.clone()
    }

    /// Run `f` on the history (read-only use: summaries).
    pub fn with_history<R>(&self, f: impl FnOnce(&BoardHistory) -> R) -> R {
        f(&self.lock())
    }

    /// Subscribe and take the replay in one step, so no event falls
    /// between the two.
    pub fn connect(&self) -> Replay {
        let h = self.lock();
        let live = self.tx.subscribe();
        let start = h
            .events
            .iter()
            .rposition(|e| matches!(e.event, BoardEvent::BoardLoaded(_)))
            .unwrap_or(h.events.len());
        let frames = h.events[start..].iter().map(event_frame).collect();
        let router = self.router_status();
        Replay { frames, latest_seq: h.latest_seq(), router, live }
    }

    /// Recover a client whose receiver lagged: a fresh receiver plus every
    /// frame after `after` from the history.
    pub fn catch_up(&self, after: u64) -> (Vec<Frame>, broadcast::Receiver<Frame>) {
        let h = self.lock();
        let live = self.tx.subscribe();
        let start = h.events.partition_point(|e| e.seq <= after);
        (h.events[start..].iter().map(event_frame).collect(), live)
    }

    pub fn router_status(&self) -> RouterStatus {
        self.router.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Record and broadcast a router state change (no-op if unchanged).
    pub fn set_router_status(&self, status: RouterStatus) {
        let mut cur = self.router.lock().unwrap_or_else(|e| e.into_inner());
        if *cur == status {
            return;
        }
        *cur = status.clone();
        let json = serde_json::to_string(&WsServerMessage::RouterState(status)).expect("serializes");
        let _ = self.tx.send(Frame { seq: None, json: json.into() });
    }
}
