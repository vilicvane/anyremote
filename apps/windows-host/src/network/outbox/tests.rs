use super::*;
use crate::network::write_events;
use anyremote_session::{
    ErrorCode, Failure, Geometry, RequestId, WindowBitmap, WindowInfo, WindowRole, read_message,
};
use std::time::Duration;

pub(crate) fn opened(id: u64) -> ServerEvent {
    ServerEvent::WindowOpened {
        window: WindowInfo {
            window_id: id,
            app_id: id,
            role: WindowRole::Independent,
            parent_window_id: None,
            title: format!("synthetic catalogue {id}"),
            app_name: None,
            app_group_id: None,
            process_id: 1,
            process_start_time: None,
            dpi: 96,
            monitor_dpi: 96,
            geometry: Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [0, 0, 100, 100],
                client: [0, 0, 100, 100],
                capture_origin: [0, 0],
            },
            visible: true,
            enabled: true,
            minimized: false,
            foreground: false,
            frame: None,
            mode: None,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            no_activate: false,
            fullscreen: false,
        },
    }
}

pub(crate) fn input_reply() -> ServerEvent {
    ServerEvent::Error {
        request_id: RequestId::new(90).unwrap(),
        attachment: Some(1),
        error: Failure {
            code: ErrorCode::InvalidRequest,
            message: "synthetic input refusal".into(),
        },
    }
}

pub(crate) fn image() -> ServerEvent {
    ServerEvent::LauncherIcon {
        request_id: RequestId::new(1).unwrap(),
        launcher_id: "fixture".into(),
        image: Some(WindowBitmap {
            width: 48,
            height: 48,
            rgba: vec![255; 48 * 48 * 4],
        }),
    }
}

#[tokio::test]
async fn full_catalog_replacement_preserves_wire_order_and_independent_input() {
    let (sender, control, input) = channel();
    let count = crate::family::MAX_MEMBERS as u64;
    let mut expected = Vec::new();
    expected.extend((1..=count).map(opened));
    // A correlated bitmap must retain its exact position among notifications.
    expected.push(image());
    expected.extend((1..=count).map(|window_id| ServerEvent::WindowClosed { window_id }));
    expected.extend((1..=count).map(|app_id| ServerEvent::AppClosed { app_id }));
    expected.extend((count + 1..=2 * count).map(opened));
    for event in &expected {
        event.validate().unwrap();
        sender.try_send(Outbound::Control(event.clone())).unwrap();
    }
    sender.try_send(Outbound::Input(input_reply())).unwrap();
    // No receiver ran during the actor's complete initial/replacement burst.
    assert!(sender.try_send(Outbound::Control(opened(9999))).is_err());
    drop(sender);

    let (control_writer, mut control_reader) = tokio::io::duplex(64);
    let (input_writer, mut input_reader) = tokio::io::duplex(64);
    let control_task = tokio::spawn(write_events(
        control_writer,
        control,
        "control reply deadline",
    ));
    let input_task = tokio::spawn(write_events(input_writer, input, "input reply deadline"));
    // The control writer is deliberately blocked after 64 bytes. Its full
    // catalogue and bitmap cannot block the independently scheduled input lane.
    let reply: ServerEvent =
        tokio::time::timeout(Duration::from_secs(5), read_message(&mut input_reader))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(reply, input_reply());
    assert!(!control_task.is_finished());
    for event in expected {
        let received: ServerEvent = read_message(&mut control_reader).await.unwrap();
        assert_eq!(received, event);
    }
    control_task.await.unwrap().unwrap();
    input_task.await.unwrap().unwrap();
}

#[test]
fn bitmap_and_input_budgets_do_not_borrow_catalog_slots_or_free_on_dequeue() {
    let (sender, mut control, mut input) = channel();
    for _ in 0..ORDINARY_CAPACITY {
        sender.try_send(Outbound::Control(image())).unwrap();
    }
    assert!(sender.try_send(Outbound::Control(image())).is_err());
    sender.try_send(Outbound::Control(opened(1))).unwrap();
    for _ in 0..INPUT_CAPACITY {
        sender.try_send(Outbound::Input(input_reply())).unwrap();
    }
    assert!(sender.try_send(Outbound::Input(input_reply())).is_err());
    let writing_image = control.try_recv().unwrap();
    let writing_input = input.try_recv().unwrap();
    assert!(sender.try_send(Outbound::Control(image())).is_err());
    assert!(sender.try_send(Outbound::Input(input_reply())).is_err());
    drop((writing_image, writing_input));
    sender.try_send(Outbound::Control(image())).unwrap();
    sender.try_send(Outbound::Input(input_reply())).unwrap();
}

#[test]
fn failed_or_abandoned_reservations_return_capacity_and_closed_lanes_fail() {
    let (sender, control, input) = channel();
    for _ in 0..2 * CATALOG_CAPACITY {
        drop(sender.reserve(Outbound::Control(opened(1))).unwrap());
    }
    for id in 1..=CATALOG_CAPACITY {
        sender
            .try_send(Outbound::Control(opened(id as u64)))
            .unwrap();
    }
    assert_eq!(
        sender.try_send(Outbound::Control(opened(1))),
        Err(ReserveError::Full("catalog"))
    );
    drop(control);
    assert_eq!(
        sender.try_send(Outbound::Control(opened(1))),
        Err(ReserveError::Closed("catalog"))
    );
    assert_eq!(
        sender.try_send(Outbound::Control(image())),
        Err(ReserveError::Closed("ordinary"))
    );
    sender.try_send(Outbound::Input(input_reply())).unwrap();
    drop(input);
    assert_eq!(
        sender.try_send(Outbound::Input(input_reply())),
        Err(ReserveError::Closed("input"))
    );
}

#[test]
fn loss_and_reacquisition_of_a_visual_share_one_press_sequence() {
    use anyremote_session::drag_feedback::{END, Packet};
    let (tx, _, _) = channel();
    let rx = tx.feedback();
    let seq = || rx.borrow().as_ref().unwrap().header.sequence;
    let sample = || {
        let mut p = Packet::end(2, 7);
        p.header.sequence = 1;
        p
    };
    tx.publish_visual_sample(sample());
    assert_eq!(seq(), 1);
    tx.publish_visual_sample(Packet::end(2, 7));
    assert_eq!(seq(), 2);
    tx.publish_visual_sample(sample());
    assert_eq!(seq(), 3);
    tx.publish_feedback(Packet::end(2, 7));
    tx.publish_visual_sample(sample());
    assert_eq!(seq(), END);
    tx.publish_visual_sample(Packet::end(2, 8));
    assert_eq!(seq(), 1);
}
