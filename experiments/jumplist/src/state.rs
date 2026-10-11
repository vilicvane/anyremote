//! Replay complete, successfully committed publication transactions only.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    pub app_id: String,
    pub parts: Vec<Value>,
}
#[derive(Default)]
struct Object {
    app_id: Option<String>,
    pending: Option<Vec<Value>>,
}
pub fn replay(events: impl IntoIterator<Item = Value>) -> BTreeMap<String, Snapshot> {
    let mut objects = BTreeMap::<u64, Object>::new();
    let mut committed = BTreeMap::new();
    for event in events {
        if event["hr"].as_i64().is_none_or(|hr| hr < 0) {
            continue;
        }
        let Some(id) = event["this"].as_u64() else {
            continue;
        };
        let object = objects.entry(id).or_default();
        match event["kind"].as_str() {
            Some("set_app_id") => object.app_id = event["app_id"].as_str().map(str::to_owned),
            Some("begin") => object.pending = Some(Vec::new()),
            Some("category" | "tasks" | "known") => {
                // An incomplete object snapshot must never become a complete published list.
                if event["captured"]["capture_error"].is_string() {
                    object.pending = None;
                } else if let Some(parts) = &mut object.pending {
                    parts.push(event);
                }
            }
            Some("abort") => object.pending = None,
            Some("commit") => {
                if let (Some(app_id), Some(parts)) = (&object.app_id, object.pending.take()) {
                    committed.insert(
                        app_id.clone(),
                        Snapshot {
                            app_id: app_id.clone(),
                            parts,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    committed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn event(kind: &str) -> Value {
        json!({"kind":kind,"hr":0,"this":10,"app_id":"fixture"})
    }
    #[test]
    fn abort_failed_and_incomplete_publications_do_not_replace_snapshot() {
        let initial = vec![
            event("set_app_id"),
            event("begin"),
            event("tasks"),
            event("commit"),
        ];
        let expected = replay(initial.clone());
        for suffix in [
            vec![event("begin"), event("category"), event("abort")],
            vec![event("begin"), event("category")],
            vec![
                event("begin"),
                event("category"),
                json!({"kind":"commit","this":10,"hr":-1}),
            ],
        ] {
            assert_eq!(replay(initial.iter().cloned().chain(suffix)), expected);
        }
    }
    #[test]
    fn late_observer_recovers_only_after_complete_successful_transaction() {
        assert!(replay(vec![event("set_app_id"), event("tasks"), event("commit")]).is_empty());
        assert_eq!(
            replay(vec![
                event("set_app_id"),
                event("begin"),
                event("tasks"),
                event("commit")
            ])
            .len(),
            1
        );
    }
    #[test]
    fn unreadable_object_never_publishes_partial_list() {
        assert!(
            replay(vec![
                event("set_app_id"),
                event("begin"),
                json!({"kind":"tasks","this":10,"hr":0,"captured":{"capture_error":"failed"}}),
                event("commit")
            ])
            .is_empty()
        );
    }
}
