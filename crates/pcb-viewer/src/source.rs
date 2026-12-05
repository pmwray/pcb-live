//! Where events come from: the built-in demo player, or a `pcb-bridge`
//! WebSocket hub. Both only ever append `EventEnvelope`s to the history.

use pcb_core::{BoardEvent, DemoBoardGenerator, WsClientMessage, WsServerMessage};

/// Plays the demo routing script into the history at a steady rate.
pub struct DemoPlayer {
    script: Vec<BoardEvent>,
    next: usize,
    pub playing: bool,
    /// Events per second while playing.
    pub rate: f64,
    budget: f64,
    /// Events still to release for a step, in addition to normal playback.
    step: Option<StepUntil>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepUntil {
    /// Up to (not including) the next `NetRippedUp` after the first one.
    NextNet { seen_rip: bool },
    /// Up to and including the next `SearchWavefront`.
    NextWavefront,
}

impl DemoPlayer {
    pub fn new() -> Self {
        Self {
            script: DemoBoardGenerator::new().routing_script(),
            next: 0,
            playing: true,
            rate: 40.0,
            budget: 0.0,
            step: None,
        }
    }

    pub fn board_event() -> BoardEvent {
        BoardEvent::BoardLoaded(DemoBoardGenerator::new().board())
    }

    pub fn rewind(&mut self) {
        self.next = 0;
        self.budget = 0.0;
        self.step = None;
    }

    pub fn finished(&self) -> bool {
        self.next >= self.script.len()
    }

    pub fn progress(&self) -> (usize, usize) {
        (self.next, self.script.len())
    }

    pub fn step_net(&mut self) {
        self.step = Some(StepUntil::NextNet { seen_rip: false });
    }

    pub fn step_wavefront(&mut self) {
        self.step = Some(StepUntil::NextWavefront);
    }

    /// Events due after `dt` seconds.
    pub fn poll(&mut self, dt: f64) -> Vec<BoardEvent> {
        let mut out = Vec::new();
        if let Some(mut step) = self.step.take() {
            while let Some(e) = self.script.get(self.next) {
                match (&mut step, e) {
                    (StepUntil::NextNet { seen_rip }, BoardEvent::NetRippedUp { .. }) => {
                        if *seen_rip {
                            break;
                        }
                        *seen_rip = true;
                    }
                    (StepUntil::NextWavefront, BoardEvent::SearchWavefront { .. }) => {
                        out.push(e.clone());
                        self.next += 1;
                        return out;
                    }
                    _ => {}
                }
                out.push(e.clone());
                self.next += 1;
            }
            return out;
        }
        if !self.playing {
            return out;
        }
        self.budget = (self.budget + dt * self.rate).min(self.rate); // no burst after a stall
        while self.budget >= 1.0 {
            let Some(e) = self.script.get(self.next) else {
                self.budget = 0.0;
                break;
            };
            out.push(e.clone());
            self.next += 1;
            self.budget -= 1.0;
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkStatus {
    Connecting,
    Connected,
    Closed(String),
}

/// What the link produced this frame.
pub enum LinkEvent {
    Opened,
    Message(WsServerMessage),
    BadFrame(String),
    Closed(String),
}

/// WebSocket connection to `pcb-bridge`.
pub struct WsLink {
    pub url: String,
    pub status: LinkStatus,
    sender: ewebsock::WsSender,
    receiver: ewebsock::WsReceiver,
}

impl WsLink {
    pub fn connect(url: &str, ctx: &egui::Context) -> Result<Self, String> {
        let ctx = ctx.clone();
        let (sender, receiver) = ewebsock::connect_with_wakeup(
            url,
            ewebsock::Options::default(),
            move || ctx.request_repaint(),
        )?;
        Ok(Self {
            url: url.to_string(),
            status: LinkStatus::Connecting,
            sender,
            receiver,
        })
    }

    pub fn poll(&mut self) -> Vec<LinkEvent> {
        let mut out = Vec::new();
        while let Some(ev) = self.receiver.try_recv() {
            match ev {
                ewebsock::WsEvent::Opened => {
                    self.status = LinkStatus::Connected;
                    out.push(LinkEvent::Opened);
                }
                ewebsock::WsEvent::Message(ewebsock::WsMessage::Text(text)) => {
                    match serde_json::from_str::<WsServerMessage>(&text) {
                        Ok(m) => out.push(LinkEvent::Message(m)),
                        Err(e) => out.push(LinkEvent::BadFrame(e.to_string())),
                    }
                }
                ewebsock::WsEvent::Message(_) => {}
                ewebsock::WsEvent::Error(e) => {
                    self.status = LinkStatus::Closed(e.clone());
                    out.push(LinkEvent::Closed(e));
                }
                ewebsock::WsEvent::Closed => {
                    self.status = LinkStatus::Closed("closed by server".into());
                    out.push(LinkEvent::Closed("closed by server".into()));
                }
            }
        }
        out
    }

    pub fn send(&mut self, msg: &WsClientMessage) {
        if self.status == LinkStatus::Connected {
            if let Ok(text) = serde_json::to_string(msg) {
                self.sender.send(ewebsock::WsMessage::Text(text));
            }
        }
    }
}
