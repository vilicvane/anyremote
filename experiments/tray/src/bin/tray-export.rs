use anyremote_tray_probe::model::Snapshot;
fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let input = std::fs::read_to_string(&args[1])?;
    let mut state = Snapshot::default();
    let mut identity = serde_json::Value::Null;
    for line in input.lines() {
        let Ok(e) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if e["kind"] == "capture" && e["ok"] == true {
            state.apply(&e);
            identity = serde_json::json!({"hwnd":e["hwnd"],"id":e["id"],"guid":e["guid"]});
        }
    }
    let out = serde_json::json!({"identity":identity,"complete":state.complete(),"state":state});
    std::fs::write(&args[2], serde_json::to_vec_pretty(&out)?)?;
    Ok(())
}
