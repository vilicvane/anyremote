//! Attach to tmux without a network transport; reads its first output and detaches.
#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> std::io::Result<()> {
    use anyremote_terminal::linux::{Name, Size, Tmux};
    let tmux = Tmux::new(Name::new("anyremote-example")?);
    let attachment = tmux.attach(&Name::new("example")?, Size::new(80, 24)?)?;
    let mut bytes = [0; 4096];
    let count = attachment.pty().read(&mut bytes).await?;
    println!("Received {count} terminal bytes. Session remains in tmux -L anyremote-example.");
    attachment.detach().await
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This example requires Linux and tmux.");
}
