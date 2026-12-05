//! Wire format of the WebSocket frames (SPEC 9.4).

use pcb_core::{
    BoardEvent, BridgeCommand, DemoBoardGenerator, EventEnvelope, EventSource, LayerId, RouteOptions,
    RouterStatus, Severity, WsClientMessage, WsServerMessage,
};
use serde_json::{json, Value};

#[test]
fn client_frames_are_type_payload_tagged() {
    let m = WsClientMessage::Command(BridgeCommand::RerouteNets {
        net_names: vec!["GND".into()],
        options: None,
    });
    assert_eq!(
        serde_json::to_value(&m).unwrap(),
        json!({"type": "Command", "payload": {"RerouteNets": {"net_names": ["GND"]}}})
    );
    let m = WsClientMessage::Command(BridgeCommand::LoadDemoBoard);
    assert_eq!(
        serde_json::to_value(&m).unwrap(),
        json!({"type": "Command", "payload": "LoadDemoBoard"})
    );
    let m = WsClientMessage::PublishEvent {
        source: EventSource::KiCad10Ipc,
        event: BoardEvent::FootprintMoved {
            reference: "U1".into(),
            x_mm: 1.5,
            y_mm: 2.0,
            rotation_deg: 90.0,
            layer: LayerId::BCu,
        },
    };
    assert_eq!(
        serde_json::to_value(&m).unwrap(),
        json!({"type": "PublishEvent", "payload": {
            "source": "KiCad10Ipc",
            "event": {"FootprintMoved": {
                "reference": "U1", "x_mm": 1.5, "y_mm": 2.0, "rotation_deg": 90.0, "layer": "BCu"}}}})
    );
}

#[test]
fn server_frames_are_type_payload_tagged() {
    let m = WsServerMessage::ReplayComplete { latest_seq: 42 };
    assert_eq!(
        serde_json::to_value(&m).unwrap(),
        json!({"type": "ReplayComplete", "payload": {"latest_seq": 42}})
    );
    let m = WsServerMessage::Error { message: "nope".into() };
    assert_eq!(
        serde_json::to_value(&m).unwrap(),
        json!({"type": "Error", "payload": {"message": "nope"}})
    );
}

#[test]
fn other_layers_serialise_as_tagged_ordinals() {
    let v = serde_json::to_value(LayerId::from_kicad_name("F.Mask").unwrap()).unwrap();
    assert_eq!(v, json!({"Other": 1}));
}

#[test]
fn every_event_round_trips() {
    let mut events: Vec<BoardEvent> = vec![BoardEvent::BoardLoaded(DemoBoardGenerator::new().board())];
    events.extend(DemoBoardGenerator::new().routing_script());
    events.push(BoardEvent::AnnotationAdded {
        id: "a".into(),
        x_mm: 1.0,
        y_mm: 2.0,
        text: "t".into(),
        severity: Severity::Error,
    });
    events.push(BoardEvent::AnnotationCleared { id: None });
    events.push(BoardEvent::SegmentRemoved { segment_id: u64::MAX });
    events.push(BoardEvent::ViaRemoved { via_id: 7 });
    events.push(BoardEvent::ZonesRefilled {
        zones: DemoBoardGenerator::new().board().zones.into_values().collect(),
    });
    for (i, event) in events.into_iter().enumerate() {
        let env = EventEnvelope {
            seq: i as u64 + 1,
            timestamp_ms: 1000 + i as u64,
            source: EventSource::EmbeddedRouter,
            event,
        };
        let frame = WsServerMessage::Event(env);
        let text = serde_json::to_string(&frame).unwrap();
        let back: WsServerMessage = serde_json::from_str(&text).unwrap();
        assert_eq!(frame, back);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "Event");
    }
}

#[test]
fn amended_frames_round_trip_and_old_frames_still_parse() {
    // A SPEC 9.4 frame without options.
    let old: WsClientMessage =
        serde_json::from_value(json!({"type": "Command", "payload": {"RerouteNets": {"net_names": ["A"]}}})).unwrap();
    assert_eq!(old, WsClientMessage::Command(BridgeCommand::RerouteNets { net_names: vec!["A".into()], options: None }));

    let m = WsClientMessage::Command(BridgeCommand::RerouteNets {
        net_names: vec![],
        options: Some(RouteOptions {
            excluded_layers: Some(vec![LayerId::In1Cu]),
            trace_width_mm: Some(0.25),
            ..Default::default()
        }),
    });
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["payload"]["RerouteNets"]["options"]["excluded_layers"], json!(["In1Cu"]));
    assert_eq!(serde_json::from_value::<WsClientMessage>(v).unwrap(), m);
    // Partial options fill in the rest with None.
    let partial: RouteOptions = serde_json::from_value(json!({"via_cost": 20.0})).unwrap();
    assert_eq!(partial.via_cost, Some(20.0));
    assert_eq!(partial.excluded_layers, None);

    for cmd in [
        BridgeCommand::SetRouterPaused { paused: true },
        BridgeCommand::StepNet,
        BridgeCommand::StepWavefront,
        BridgeCommand::CancelRoute,
        BridgeCommand::SetWavefrontInterval { interval: 100 },
    ] {
        let m = WsClientMessage::Command(cmd);
        let back: WsClientMessage = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
    }
    assert_eq!(
        serde_json::to_value(WsClientMessage::Command(BridgeCommand::StepNet)).unwrap(),
        json!({"type": "Command", "payload": "StepNet"})
    );

    let st = WsServerMessage::RouterState(RouterStatus { running: true, paused: false, stage_id: Some("s1".into()) });
    assert_eq!(
        serde_json::to_value(&st).unwrap(),
        json!({"type": "RouterState", "payload": {"running": true, "paused": false, "stage_id": "s1"}})
    );
}
