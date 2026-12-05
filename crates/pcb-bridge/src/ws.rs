//! WebSocket hub server (SPEC 6.1): replay on connect, then live frames;
//! `PublishEvent` and `Command` from any client.

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use pcb_core::{EventSource, WsClientMessage, WsServerMessage};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::engine::Engine;

/// Accept clients until the listener fails.
pub async fn serve(listener: TcpListener, engine: Arc<Engine>) {
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                let engine = engine.clone();
                tokio::spawn(async move {
                    if let Err(e) = client(stream, engine).await {
                        eprintln!("pcb-bridge: client {addr}: {e}");
                    }
                });
            }
            Err(e) => {
                eprintln!("pcb-bridge: accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

fn text(msg: &WsServerMessage) -> Message {
    Message::text(serde_json::to_string(msg).expect("server messages serialize"))
}

async fn client(stream: TcpStream, engine: Arc<Engine>) -> Result<(), String> {
    stream.set_nodelay(true).ok();
    let ws = tokio_tungstenite::accept_async(stream).await.map_err(|e| e.to_string())?;
    let (mut sink, mut incoming) = ws.split();

    let replay = engine.hub.connect();
    let mut sent = 0u64;
    for f in replay.frames {
        sink.feed(Message::text(f.json.as_ref())).await.map_err(|e| e.to_string())?;
        sent = f.seq.unwrap_or(sent);
    }
    sink.feed(text(&WsServerMessage::ReplayComplete { latest_seq: replay.latest_seq })).await.map_err(|e| e.to_string())?;
    sink.feed(text(&WsServerMessage::RouterState(replay.router))).await.map_err(|e| e.to_string())?;
    sink.flush().await.map_err(|e| e.to_string())?;
    sent = sent.max(replay.latest_seq);
    let mut live = replay.live;

    // Errors for this client (bad frames, failed commands) come back here,
    // since commands run on their own tasks.
    let (err_tx, mut err_rx) = mpsc::unbounded_channel::<String>();

    loop {
        tokio::select! {
            frame = live.recv() => match frame {
                Ok(f) => match f.seq {
                    Some(seq) if seq <= sent => {}
                    seq => {
                        sink.send(Message::text(f.json.as_ref())).await.map_err(|e| e.to_string())?;
                        sent = seq.unwrap_or(sent);
                    }
                },
                Err(RecvError::Lagged(_)) => {
                    // Too far behind for the broadcast buffer: resend from the history.
                    let (frames, rx) = engine.hub.catch_up(sent);
                    live = rx;
                    for f in frames {
                        sink.feed(Message::text(f.json.as_ref())).await.map_err(|e| e.to_string())?;
                        sent = f.seq.unwrap_or(sent);
                    }
                    // A state change may have been among the dropped frames.
                    sink.feed(text(&WsServerMessage::RouterState(engine.hub.router_status()))).await.map_err(|e| e.to_string())?;
                    sink.flush().await.map_err(|e| e.to_string())?;
                }
                Err(RecvError::Closed) => return Ok(()),
            },
            Some(message) = err_rx.recv() => {
                sink.send(text(&WsServerMessage::Error { message })).await.map_err(|e| e.to_string())?;
            }
            msg = incoming.next() => match msg {
                None => return Ok(()),
                Some(Err(e)) => return Err(e.to_string()),
                Some(Ok(Message::Text(t))) => handle(&engine, t.as_str(), &err_tx),
                Some(Ok(Message::Close(_))) => return Ok(()),
                Some(Ok(_)) => {} // pings are answered by tungstenite; binary is ignored
            },
        }
    }
}

fn handle(engine: &Arc<Engine>, text: &str, errors: &mpsc::UnboundedSender<String>) {
    match serde_json::from_str::<WsClientMessage>(text) {
        Ok(WsClientMessage::PublishEvent { source, event }) => {
            engine.hub.publish(source, event);
        }
        Ok(WsClientMessage::Command(cmd)) => {
            let engine = engine.clone();
            let errors = errors.clone();
            tokio::spawn(async move {
                eprintln!("pcb-bridge: command {cmd:?}");
                // Commands from clients route as the embedded router.
                if let Err(e) = engine.command(cmd, EventSource::EmbeddedRouter).await {
                    let _ = errors.send(e);
                }
            });
        }
        Err(e) => {
            let _ = errors.send(format!("bad frame: {e}"));
        }
    }
}
