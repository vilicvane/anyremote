use anyremote_taskbar_tabs_probe::model::Snapshot;
use std::io::BufRead;
fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let mut snapshot = Snapshot {
        complete: args.iter().any(|s| s == "--from-start"),
        ..Default::default()
    };
    for line in std::io::BufReader::new(std::fs::File::open(&args[1])?).lines() {
        if let Ok(event) = serde_json::from_str::<serde_json::Value>(&line?) {
            snapshot.observe(&event)?;
        }
    }
    std::fs::write(&args[2], serde_json::to_vec(&snapshot)?)?;
    Ok(())
}
