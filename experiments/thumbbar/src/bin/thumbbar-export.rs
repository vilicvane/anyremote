use anyremote_thumbbar_probe::model::{Button, Toolbar};
use anyremote_thumbbar_probe::progress::Progress;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    anyhow::ensure!(
        args.len() == 3 || (args.len() == 4 && args[3] == "--from-first-publication"),
        "usage: thumbbar-export LOG OUTPUT [--from-first-publication]"
    );
    let mut toolbar = if args.len() == 4 {
        Toolbar::from_first_publication()
    } else {
        Toolbar::default()
    };
    let mut hwnd = 0;
    let mut clicks = Vec::new();
    let mut progress = BTreeMap::<u64, Progress>::new();
    for line in std::fs::read_to_string(&args[1])?.lines() {
        let record: Value = serde_json::from_str(line)?;
        let succeeded = record["hr"].as_i64().is_some_and(|hr| hr >= 0);
        match record["kind"].as_str().unwrap_or_default() {
            "progress_state" | "progress_value" => {
                let window = record["hwnd"].as_u64().unwrap();
                if hwnd == 0 {
                    hwnd = window;
                }
                let state = progress.entry(window).or_insert_with(|| {
                    if args.len() == 4 {
                        Progress::before_first_publication()
                    } else {
                        Progress::default()
                    }
                });
                if record["kind"] == "progress_state" {
                    state.set_state(record["flag"].as_u64().unwrap() as u32, succeeded);
                } else {
                    state.set_value(
                        record["completed"].as_str().unwrap().parse()?,
                        record["total"].as_str().unwrap().parse()?,
                        succeeded,
                    );
                }
            }
            "add" | "update" if record["buttons"].is_array() => {
                hwnd = record["hwnd"].as_u64().unwrap();
                let buttons: Vec<Button> = serde_json::from_value(record["buttons"].clone())?;
                if record["kind"] == "add" {
                    toolbar.add(buttons, succeeded)
                } else {
                    toolbar.update(buttons, succeeded)
                }
            }
            "list" if succeeded && record["images"].is_array() => {
                toolbar.images = Some(serde_json::from_value(record["images"].clone())?)
            }
            "click" => clicks.push(record),
            _ => {}
        }
    }
    // Deliberately ignore every oracle_* record. They only belong to the verifier.
    std::fs::write(
        &args[2],
        serde_json::to_vec_pretty(
            &json!({"hwnd":hwnd,"toolbar":toolbar,"clicks":clicks,"progress":progress}),
        )?,
    )?;
    Ok(())
}
