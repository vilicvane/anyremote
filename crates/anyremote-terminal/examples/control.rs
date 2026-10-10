//! Connect to a pane without displaying the tmux frontend.
#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> std::io::Result<()> {
    use anyremote_terminal::linux::{Name, Tmux, control::Event};
    let tmux = Tmux::new(Name::new("anyremote-control-example")?);
    let mut control = tmux.control(&Name::new("work")?).await?;
    let pane = control.list_panes().await?.remove(0);
    control.select_output(pane.id).await?;
    let snapshot = control.snapshot(pane.id).await?;
    println!(
        "{}: {}x{}, cursor {:?}",
        pane.id,
        pane.size.columns(),
        pane.size.rows(),
        snapshot.state.cursor
    );
    control
        .input(pane.id, b"printf 'hello from a pane\\n'\r")
        .await?;
    loop {
        if let Event::Output { pane, bytes } = control.next_event().await? {
            println!("{pane}: {bytes:?}");
            break;
        }
    }
    control.detach().await
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This example requires Linux and tmux.");
}
