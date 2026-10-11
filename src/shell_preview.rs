//! Lab attachment to the established APP viewer. The vendored component owns
//! only its Shell flyout; this viewer keeps video, IME, layout and native chrome.

use super::*;
use anyremote_shell_preview_lab::{
    Update,
    client::{Attachment, Boundary, Callbacks},
    transport,
};
use serde::Deserialize;
use tokio::{
    runtime::Runtime,
    sync::{mpsc, watch},
};

#[derive(Deserialize)]
struct Record {
    connect: std::net::SocketAddr,
    certificate: PathBuf,
    token_file: PathBuf,
    external_app: bool,
    target_window: u64,
    target_pid: u32,
}

pub(super) fn cleanup_identity(
    shared: &Shared,
    target_window: u64,
    target_pid: u32,
    target_verified: &Cell<bool>,
) -> Result<Option<FrameIdentity>> {
    if !shared.connected {
        return Ok(None);
    }
    if let Some(frame) = &shared.frame {
        ensure!(
            frame.response.source_hwnd == target_window && frame.response.source_pid == target_pid,
            "APP stream does not match the Shell preview target"
        );
        target_verified.set(true);
    } else if !target_verified.get() {
        return Ok(None);
    }
    // Identity verification does not require input-ready geometry. A deferred
    // viewport can make the first received frame unusable until this boundary
    // releases; waiting for that same geometry here would form a cycle.
    Ok(Some(shared.usable_frame().map_or(
        FrameIdentity {
            surface: None,
            width: 0,
            height: 0,
            pid: target_pid,
            hwnd: target_window,
            geometry_generation: 0,
        },
        |frame| frame.identity(),
    )))
}

pub struct Integration {
    // Drop the UI attachment while both its connection and runtime still exist.
    attachment: Option<Attachment>,
    endpoint: quinn::Endpoint,
    worker: tokio::task::JoinHandle<()>,
    _runtime: Runtime,
}

impl Integration {
    /// The boxed Ui and its HWND must outlive this attachment, on this UI thread.
    pub unsafe fn attach(hwnd: HWND, app_id: &str, ui: &Ui, path: &Path) -> Result<Self> {
        let record: Record = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            record.external_app,
            "Shell source must use --external-app; the APP host owns DPI and pixels"
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let (endpoint, connection) = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(10),
                transport::connect(record.connect, &record.certificate),
            )
            .await?
        })?;
        let token = fs::read_to_string(&record.token_file)?;
        let (commands, incoming) = mpsc::channel(64);
        let (publish, updates) = watch::channel(Arc::new(Update::default()));
        let worker = runtime.spawn(async move {
            if let Err(error) = transport::client_io(connection, token, incoming, publish).await {
                eprintln!("Shell preview connection: {error:#}");
            }
        });
        let ui_pointer = ui as *const Ui;
        let current = Cell::new(None::<Boundary>);
        let target_verified = Cell::new(false);
        let boundary = Box::new(move |intent: Boundary| {
            // Attachment callbacks run only on the owning UI thread. Ui is a
            // stable Box, and Integration is explicitly removed before Ui drops.
            let ui = unsafe { &*ui_pointer };
            if intent == Boundary::Released {
                current.set(None);
                ui.events.lock().unwrap().end_shell_boundary();
                ui.telemetry.trace("shell_input_released", json!({}));
                return true;
            }
            // A failed primary connection may never produce a first frame.
            // Check failure before waiting for target identity, so the helper
            // cannot retain an input lease after the APP channel has stopped.
            let failed = {
                let queue = ui.events.lock().unwrap();
                queue.shell_boundary_failed || queue.closed
            };
            if failed {
                ui.telemetry.trace("shell_input_boundary_failed", json!({}));
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return false;
            }
            if current.get().is_none() {
                let identity = match cleanup_identity(
                    &ui.shared.lock().unwrap(),
                    record.target_window,
                    record.target_pid,
                    &target_verified,
                ) {
                    Ok(Some(identity)) => identity,
                    Ok(None) => return false,
                    Err(error) => {
                        ui.telemetry.trace("shell_target_mismatch", json!({"expected_hwnd":record.target_window,"expected_pid":record.target_pid}));
                        eprintln!("Shell preview target: {error:#}");
                        unsafe {
                            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                        return false;
                    }
                };
                // Native input reset also cancels remote TSF composition. Clear
                // local composition before suspending admission of new input.
                unsafe {
                    cancel_capture(hwnd, ui, true);
                    clear_preedit(hwnd, ui, true);
                    for child in ui.children.borrow().iter() {
                        cancel_capture(child.hwnd, &child.ui, true);
                        clear_preedit(child.hwnd, &child.ui, true);
                    }
                }
                ui.events.lock().unwrap().begin_shell_boundary(identity);
                current.set(Some(intent));
                ui.telemetry.trace(
                    "shell_input_boundary",
                    json!({"intent":format!("{intent:?}")}),
                );
            }
            let mut queue = ui.events.lock().unwrap();
            queue.set_shell_admission(intent == Boundary::Focus(true));
            current.set(Some(intent));
            if queue.shell_boundary_failed || queue.closed {
                ui.telemetry.trace("shell_input_boundary_failed", json!({}));
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return false;
            }
            if queue.shell_boundary_acquired {
                return true;
            }
            if queue.shell_boundary_ready() {
                queue.shell_boundary_acquired = true;
                ui.telemetry.trace(
                    "shell_input_acquired",
                    json!({"last_ack":queue.last_ack_seq}),
                );
                true
            } else {
                false
            }
        });
        let family = Box::new(move |other| unsafe { is_family_carrier(other, &*ui_pointer) });
        let close_endpoint = endpoint.clone();
        let stopped = Box::new(move |reason: &str| {
            close_endpoint.close(0_u8.into(), b"APP preview attachment stopped");
            unsafe {
                (&*ui_pointer)
                    .telemetry
                    .trace("shell_attachment_stopped", json!({"reason":reason}));
                // Fail closed: don't run two input controllers after losing the
                // acknowledgement that proves the Shell pointer was released.
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        });
        let attachment = {
            let _entered = runtime.enter();
            Attachment::attach(
                hwnd,
                app_id,
                commands,
                updates,
                Callbacks {
                    boundary,
                    is_family: family,
                    stopped,
                },
            )?
        };
        // Initial viewport/configuration can establish the first APP image,
        // but no user input precedes the helper's real focus metadata.
        ui.events.lock().unwrap().shell_boundary = true;
        Ok(Self {
            attachment: Some(attachment),
            endpoint,
            worker,
            _runtime: runtime,
        })
    }

    pub fn refresh(&mut self, hwnd: HWND, ui: &Ui) {
        let failed = {
            let queue = ui.events.lock().unwrap();
            queue.closed || queue.shell_boundary_failed
        };
        if failed {
            // The Shell may already own input with no pending boundary callback.
            // A primary-channel failure must still revoke that lease immediately.
            ui.telemetry.trace("shell_primary_channel_failed", json!({}));
            self.attachment.take();
            self.endpoint.close(0_u8.into(), b"APP channel stopped");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            return;
        }
        if let Some(attachment) = self.attachment.as_mut() {
            attachment.refresh();
        }
    }

    pub unsafe fn handle_message(
        &mut self,
        message: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> Option<LRESULT> {
        self.attachment
            .as_mut()
            .and_then(|attachment| unsafe { attachment.handle_message(message, wp, lp) })
    }
}

impl Drop for Integration {
    fn drop(&mut self) {
        self.attachment.take();
        self.endpoint.close(0_u8.into(), b"APP viewer closed");
        self.worker.abort();
    }
}
