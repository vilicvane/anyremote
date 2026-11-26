use super::*;
use crate::network::outbox::{self, tests as messages};

#[test]
fn catalog_burst_uses_real_actor_reservations_without_retiring_input_or_clients() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::catalog_burst_uses_real_actor_reservations_without_retiring_input_or_clients"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let (mut runtime, _peer, legacy, connection) = broker_runtime(false, false);
        let (events, mut control, mut input) = outbox::channel();
        runtime.clients.get_mut(&connection).unwrap().events = events;
        drop(legacy);
        let before = runtime.state.snapshot();
        let count = crate::family::MAX_MEMBERS as u64;
        for id in 1..=count {
            runtime.broadcast(messages::opened(id));
        }
        for window_id in 1..=count {
            runtime.broadcast(ServerEvent::WindowClosed { window_id });
        }
        for app_id in 1..=count {
            runtime.broadcast(ServerEvent::AppClosed { app_id });
        }
        for id in count + 1..=2 * count {
            runtime.broadcast(messages::opened(id));
        }
        runtime.control_event(connection, messages::image());
        runtime.input_event(connection, messages::input_reply());
        assert!(runtime.failed_clients.is_empty());
        assert!(!runtime.clients[&connection].cancellation.is_cancelled());
        assert_eq!(runtime.state.snapshot(), before);
        assert_eq!(input.try_recv().unwrap().event, messages::input_reply());
        let mut received = Vec::new();
        while let Ok(delivery) = control.try_recv() {
            received.push(delivery.event.clone());
        }
        assert_eq!(received.len(), 4 * count as usize + 1);
        assert_eq!(received[0], messages::opened(1));
        assert_eq!(
            received[count as usize],
            ServerEvent::WindowClosed { window_id: 1 }
        );
        assert_eq!(
            received[2 * count as usize],
            ServerEvent::AppClosed { app_id: 1 }
        );
        assert_eq!(received[3 * count as usize], messages::opened(count + 1));
        assert_eq!(received.last(), Some(&messages::image()));
    });
}
