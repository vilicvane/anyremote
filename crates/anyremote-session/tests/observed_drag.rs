use anyremote_session::{InputRequest, ServerEvent};
use serde_json::{from_value, json};

#[test]
fn observation_is_optional_and_only_follows_the_corresponding_earlier_left_press() {
    let raw = json!({"id":5,"attachment":7,"command":{"Button":{"epoch":1,"mapping_id":1,"point":[4,5],"button":"Left","down":true}}});
    let old: InputRequest = from_value(raw.clone()).unwrap();
    assert!(old.observe_root_drag.is_none());
    assert_eq!(serde_json::to_value(old).unwrap(), raw);
    let mut request = raw;
    request["observe_root_drag"] = json!(2);
    let valid: InputRequest = from_value(request.clone()).unwrap();
    valid.validate().unwrap();
    request["observe_root_drag"] = json!(5);
    assert!(
        from_value::<InputRequest>(request.clone())
            .unwrap()
            .validate()
            .is_err()
    );
    request["observe_root_drag"] = json!(2);
    request["command"]["Button"]["down"] = json!(false);
    assert!(
        from_value::<InputRequest>(request)
            .unwrap()
            .validate()
            .is_err()
    );
}
#[test]
fn only_an_eligible_client_area_hit_can_offer_source_observation() {
    let raw = json!({"WindowHitTest":{"request_id":2,"attachment":7,"mapping_id":1,"window_id":3,"point":[4,5],"hit":"Caption"}});
    let old: ServerEvent = from_value(raw.clone()).unwrap();
    assert_eq!(serde_json::to_value(old).unwrap(), raw);
    let mut new = raw;
    new["WindowHitTest"]["supports_root_drag"] = json!(true);
    assert!(
        from_value::<ServerEvent>(new.clone())
            .unwrap()
            .validate()
            .is_err()
    );
    new["WindowHitTest"]["hit"] = json!("Client");
    from_value::<ServerEvent>(new.clone())
        .unwrap()
        .validate()
        .unwrap();
    new["WindowHitTest"]["supports_ordered_release"] = json!(true);
    let ordered: ServerEvent = from_value(new.clone()).unwrap();
    ordered.validate().unwrap();
    assert_eq!(serde_json::to_value(ordered).unwrap(), new);
    new["WindowHitTest"]["supports_root_drag"] = json!(false);
    assert!(from_value::<ServerEvent>(new).unwrap().validate().is_err());
}
