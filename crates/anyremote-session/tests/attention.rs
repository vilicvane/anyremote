use anyremote_session::ServerEvent;

#[test]
fn attention_is_a_nonzero_uncorrelated_hint_without_persistent_flash_state() {
    let event = ServerEvent::WindowAttention { window_id: 17 };
    event.validate().unwrap();
    assert_eq!(event.request_id(), None);
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"WindowAttention":{"window_id":17}})
    );
    let roundtrip: ServerEvent = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, event);
    assert!(
        ServerEvent::WindowAttention { window_id: 0 }
            .validate()
            .is_err()
    );
}
