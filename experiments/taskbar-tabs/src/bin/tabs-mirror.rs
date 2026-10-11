fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("snapshot path"))?;
    anyremote_taskbar_tabs_probe::app::run(Some(serde_json::from_slice(&std::fs::read(path)?)?))
}
