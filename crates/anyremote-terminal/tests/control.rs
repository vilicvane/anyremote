//! Live control-protocol tests using an isolated tmux server.
#![cfg(target_os = "linux")]
use anyremote_terminal::linux::{
    Name, Size, Tmux,
    control::{Control, Event, PaneId},
};
use std::{
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct Server(String);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.0, "kill-server"])
            .status();
    }
}

async fn output_until(control: &mut Control, pane: PaneId, needle: &[u8]) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut output = Vec::new();
        loop {
            if let Event::Output {
                pane: source,
                bytes,
            } = control.next_event().await.unwrap()
            {
                assert_eq!(source, pane, "another pane leaked into selected output");
                output.extend(bytes);

                if output.windows(needle.len()).any(|s| s == needle) {
                    return output;
                }
            }
        }
    })
    .await
    .expect("application output deadline")
}

#[tokio::test]
#[ignore = "requires Linux tmux; creates and removes its own server"]
async fn direct_panes_keep_identity_input_and_snapshot_boundary() {
    let server = Server(format!(
        "anyremote-control-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let tmux = Tmux::new(Name::new(&server.0).unwrap());
    let session = Name::new("test").unwrap();
    let mut control = tmux.control(&session).await.unwrap();
    let initial = control.list_panes().await.unwrap().remove(0);
    let pane = initial.id;
    control
        .resize_single_pane(pane, Size::new(100, 30).unwrap())
        .await
        .unwrap();
    let second = Command::new("tmux")
        .args([
            "-L",
            &server.0,
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "test",
            "-n",
            "other",
        ])
        .output()
        .unwrap();
    assert!(second.status.success());
    assert_eq!(control.list_panes().await.unwrap().len(), 2);
    control.select_output(pane).await.unwrap();
    let other = control
        .list_panes()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id != pane)
        .unwrap()
        .id;
    let mut other_control = tmux.control(&session).await.unwrap();
    other_control.select_output(other).await.unwrap();
    other_control
        .input(other, b"printf 'OTHER''_PANE_ONLY\\n'\r")
        .await
        .unwrap();
    output_until(&mut other_control, other, b"OTHER_PANE_ONLY").await;
    control
        .input(
            pane,
            "PS1='PANE_READY> '; printf 'DIR''ECT_中文\\n'\r".as_bytes(),
        )
        .await
        .unwrap();
    output_until(&mut control, pane, "DIRECT_中文".as_bytes()).await;
    // Ctrl+B must reach readline (cursor left), not become a tmux prefix.
    control.input(pane, b"echo AB\x02Z\r").await.unwrap();
    output_until(&mut control, pane, b"AZB\r\n").await;
    let snapshot = control.snapshot(pane).await.unwrap();
    assert!(
        !snapshot
            .visible
            .iter()
            .any(|row| row.windows(15).any(|s| s == b"OTHER_PANE_ONLY"))
    );
    assert!(
        snapshot
            .visible
            .iter()
            .any(|row| row.windows(3).any(|s| s == b"AZB"))
    );
    // No old application bytes may reappear after the snapshot boundary.
    control
        .input(pane, b"printf 'AF''TER_SNAPSHOT\n'\r")
        .await
        .unwrap();
    let after = output_until(&mut control, pane, b"AFTER_SNAPSHOT").await;
    assert!(!after.windows(3).any(|s| s == b"AZB"));
    // Reconnection can occur halfway through an application's escape sequence.
    // Keep the application blocked on input until after the snapshot boundary.
    control.input(pane, b"bash -c 'stty -echo; printf \"\\033[3\"; read -r x; printf \"1mCOLOR_OK\\033[0m\\n\"; stty echo'\r").await.unwrap();
    output_until(&mut control, pane, b"\x1b[3").await;
    let partial = control.snapshot(pane).await.unwrap();
    assert_eq!(partial.pending, b"\x1b[3");
    control.input(pane, b"\r").await.unwrap();
    output_until(&mut control, pane, b"1mCOLOR_OK").await;
    control.detach().await.unwrap();
    let mut control = tmux.control(&session).await.unwrap();
    assert_eq!(
        control
            .list_panes()
            .await
            .unwrap()
            .iter()
            .find(|p| p.id == pane)
            .unwrap()
            .pid,
        initial.pid
    );
    let snapshot = control.snapshot(pane).await.unwrap();
    assert!(
        snapshot
            .visible
            .iter()
            .any(|row| row.windows(14).any(|s| s == b"AFTER_SNAPSHOT"))
    );
    control.detach().await.unwrap();
    other_control
        .input(other, b"printf 'STILL''_ALIVE\\n'\r")
        .await
        .unwrap();
    output_until(&mut other_control, other, b"STILL_ALIVE").await;
    other_control.detach().await.unwrap();
}
