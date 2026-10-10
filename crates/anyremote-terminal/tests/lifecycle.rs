//! Real tmux attachment lifetime checks, isolated from the user's sessions.
#![cfg(target_os = "linux")]
use anyremote_terminal::linux::{Name, Size, Tmux};

#[test]
fn names_and_dimensions_reject_tmux_target_syntax() {
    for name in ["", "-option", "../socket", "a:b", "a.b", "a\nb"] {
        assert!(Name::new(name).is_err());
    }
    assert!(Name::new("session-1_local").is_ok());
    assert!(Size::new(0, 24).is_err());
    assert!(Size::new(80, 0).is_err());
}

struct Server(String);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::process::Command::new("tmux")
            .args(["-L", &self.0, "kill-server"])
            .status();
    }
}

#[tokio::test]
#[ignore = "requires tmux; creates an isolated server as the current user"]
async fn detach_reaps_client_and_retains_same_shell() -> std::io::Result<()> {
    let server = Server(format!("ar-test-{}", std::process::id()));
    let tmux = Tmux::new(Name::new(&server.0)?);
    let name = Name::new("lifecycle")?;
    let attachment = tmux.attach(&name, Size::new(80, 24)?)?;
    let mut bytes = [0; 4096];
    // Test deadline protects CI against a broken tmux startup.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        attachment.pty().read(&mut bytes),
    )
    .await??;
    let pid = |format| -> std::io::Result<String> {
        let output = std::process::Command::new("tmux")
            .args([
                "-L",
                &server.0,
                "display-message",
                "-p",
                "-t",
                "lifecycle",
                format,
            ])
            .output()?;
        assert!(output.status.success());
        Ok(String::from_utf8(output.stdout).unwrap())
    };
    let before = pid("#{pane_pid}")?;
    attachment.detach().await?;
    assert_eq!(pid("#{session_attached}")?.trim(), "0");
    let attachment = tmux.attach(&name, Size::new(100, 30)?)?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        attachment.pty().read(&mut bytes),
    )
    .await??;
    assert_eq!(before, pid("#{pane_pid}")?);
    attachment.detach().await?;
    Ok(())
}
