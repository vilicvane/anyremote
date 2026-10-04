//! Real local IME message validation without a second interactive Windows VM.
//! The deterministic document is deliberately separate from remote APP evidence.
use super::*;
pub(super) fn record_local_ime(
    args: Arguments,
    shared: Arc<Mutex<Shared>>,
    events: Arc<InputSignal>,
    stop: Arc<AtomicBool>,
    hwnd: usize,
    notification: Arc<AtomicBool>,
    telemetry: Arc<Telemetry>,
) {
    let result = (|| -> Result<()> {
        ensure!(
            std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
            "VM-only recorder"
        );
        let mut file = fs::File::create(args.out.join("local-ime-record.jsonl"))?;
        let mut context = anyremote_ime_bridge::model::Context {
            supported: true,
            epoch: 1,
            hwnd: hwnd as u64,
            detail: "Deterministic local IME recorder; no remote APP".into(),
            ..Default::default()
        };
        let response = Response {
            ime: Some(context.clone()),
            scene_revision: 0,
            surfaces: vec![],
            surface: None,
            window: None,
            pointer_state: Default::default(),
            kind: ResponseKind::Update,
            geometry: Some(SourceGeometry {
                generation: 1,
                applied_viewport_request_generation: 0,
                physical_width: 800,
                physical_height: 500,
                actual_dpi: 96,
                requested_client_dpi: 96,
                pending_frame: false,
                constrained: true,
                dpi_mismatch: false,
                detail: "Fixed recorder document".into(),
            }),
            seq: 0,
            frame_id: 1,
            width: 800,
            height: 500,
            timestamp_100ns: 0,
            source_pid: std::process::id(),
            source_hwnd: hwnd as u64,
            status: "Local IME recorder (no remote APP)".into(),
            input_results: vec![],
            keyboard_state: remote_wire::KeyboardState {
                epoch: 1,
                synchronized: true,
                pressed: vec![],
            },
            host_timing: None,
            cursor: None,
            caret: Some(CaretRect {
                x: 40,
                y: 80,
                width: 1,
                height: 24,
            }),
            text_style: None,
        };
        let frame = Arc::new(Frame {
            response,
            bgra: vec![255; 800 * 500 * 4].into(),
            received: Instant::now(),
            round_trip_ms: 0.0,
        });
        let identity = frame.identity();
        {
            let mut q = events.lock().unwrap();
            q.ordered.clear();
            q.latest_viewport = None;
            q.viewport_waiting = false;
            q.current_frame = Some(identity);
            q.keyboard.reset_pending = false;
            q.keyboard.synchronized = true;
            let mut s = shared.lock().unwrap();
            s.connected = true;
            s.viewport = None;
            s.geometry = frame.response.geometry.clone();
            s.frame = Some(frame);
            s.caret = Some(CaretRect {
                x: 40,
                y: 80,
                width: 1,
                height: 24,
            });
            s.ime = Some(context.clone());
            s.message = "Local IME recorder (no remote APP)".into();
            telemetry.status(&s, true);
        }
        post_ui_update(hwnd, &notification);
        let mut transactions = anyremote_ime_bridge::model::Transactions::default();
        // Two deterministic insertion points let the native IME tests change
        // focus before the first keystroke. These are fixture coordinates, not
        // an inference about a real APP's caret from its mouse position.
        let mut field = false;
        let mut caret = CaretRect {
            x: 40,
            y: 80,
            width: 1,
            height: 24,
        };
        let mut seq = 0u64;
        loop {
            let batch = {
                let mut q = events.queue.lock().unwrap();
                while q.ordered.is_empty()
                    && !q.keyboard.reset_pending
                    && q.latest_viewport.is_none()
                    && !stop.load(Ordering::Acquire)
                {
                    q = events.ready.wait(q).unwrap();
                }
                if stop.load(Ordering::Acquire) {
                    break;
                }
                q.keyboard.reset_pending = false;
                q.keyboard.synchronized = true;
                q.latest_viewport = None;
                q.viewport_waiting = false;
                q.current_frame = Some(identity);
                q.take_batch()
            };
            for item in batch {
                seq += 1;
                serde_json::to_writer(&mut file, &json!({"seq":seq,"event":item.event}))?;
                file.write_all(b"\n")?;
                use anyremote_ime_bridge::model::Operation;
                if let InputEvent::PointerBegin { y, .. } = &item.event {
                    let next = *y >= 250;
                    if next != field {
                        field = next;
                        caret = if field {
                            CaretRect {
                                x: 240,
                                y: 260,
                                width: 1,
                                height: 32,
                            }
                        } else {
                            CaretRect {
                                x: 40,
                                y: 80,
                                width: 1,
                                height: 24,
                            }
                        };
                        context.epoch += 1;
                        transactions.end("focus_changed");
                    }
                }
                if let InputEvent::Ime { operation } = item.event {
                    match operation {
                        Operation::Begin { composition, .. } => transactions.begin(composition)?,
                        Operation::Update {
                            composition,
                            serial,
                            ..
                        } => {
                            transactions.check(composition, serial)?;
                            transactions.applied(composition, serial);
                        }
                        Operation::Commit {
                            composition,
                            serial,
                            ..
                        } => {
                            transactions.check(composition, serial)?;
                            transactions.end("committed");
                        }
                        Operation::Abort { composition }
                            if transactions.active.is_some_and(|v| v.0 == composition) =>
                        {
                            transactions.end("cancelled");
                        }
                        _ => {}
                    }
                }
            }
            context.composition = transactions.active.map(|v| v.0);
            context.terminal = transactions.terminal.clone();
            let mut state = shared.lock().unwrap();
            // This is a fixed document recorder. Local window resizing changes
            // its presentation only; no remote resize is being simulated.
            state.viewport_failed_generation = state.viewport.map(|v| v.request_generation);
            state.ime = Some(context.clone());
            state.caret = Some(caret);
            state.accepted = seq;
            telemetry.status(&state, true);
            drop(state);
            post_ui_update(hwnd, &notification);
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::write(args.out.join("recorder-error.txt"), format!("{error:#}"));
    }
}
