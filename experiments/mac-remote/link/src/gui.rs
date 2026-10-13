use crate::{client::Client, framing::Frame, identity::Identity, ownership::Ownership};
use anyhow::{Result, ensure};
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, Rect};
use image::ImageDecoder;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io::Cursor,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

#[path = "gui_ime.rs"]
mod gui_ime;
use gui_ime::{DeferredInput, LocalImeGate, OrderedInput, RemoteIme};

pub fn run(address: SocketAddr, identity: PathBuf) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = eframe::run_native(
        "AnyRemote Mac — JPEG interaction lab",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 860.0]),
            ..Default::default()
        },
        Box::new(|cc| {
            Ok(Box::new(Viewer::new(
                cc,
                runtime.handle().clone(),
                address,
                identity,
            )))
        }),
    );
    runtime.shutdown_timeout(Duration::from_secs(2));
    result.map_err(|e| anyhow::anyhow!(e.to_string()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowIdentity {
    pid: i64,
    id: u64,
}

impl WindowIdentity {
    fn from_window(window: &Value) -> Option<Self> {
        Some(Self {
            pid: window["pid"].as_i64()?,
            id: window["id"].as_u64()?,
        })
    }
}

fn retained_selection(
    selected: Option<WindowIdentity>,
    windows: &[Value],
) -> Option<WindowIdentity> {
    selected.filter(|selected| {
        windows
            .iter()
            .any(|window| WindowIdentity::from_window(window) == Some(*selected))
    })
}

struct CaptureTarget {
    pid: i64,
    mode: String,
    window_id: Option<u64>,
    display_id: Option<u64>,
}

impl CaptureTarget {
    fn from_request(request: &Value) -> Option<Self> {
        Some(Self {
            pid: request["pid"].as_i64()?,
            mode: request["mode"].as_str()?.to_owned(),
            window_id: request["window_id"].as_u64(),
            display_id: request["display_id"].as_u64(),
        })
    }
    fn matches(&self, meta: &Value) -> bool {
        meta["pid"].as_i64() == Some(self.pid)
            && meta["mode"].as_str() == Some(self.mode.as_str())
            && self
                .window_id
                .is_none_or(|id| meta["window_id"].as_u64() == Some(id))
            && self
                .display_id
                .is_none_or(|id| meta["display_id"].as_u64() == Some(id))
    }
}

/// Control ACKs and media have independent ordering. Keep one candidate frame
/// until its attachment's native generation is known; never clear it on ACK.
#[derive(Default)]
struct ImageSession {
    local_generation: u64,
    target: Option<CaptureTarget>,
    native_generation: Option<u64>,
    pending: Option<Arc<Frame>>,
}

impl ImageSession {
    fn begin(&mut self, target: Option<CaptureTarget>) {
        self.local_generation += 1;
        self.target = target;
        self.native_generation = None;
        self.pending = None;
    }
    fn matches(&self, meta: &Value) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| target.matches(meta))
            && meta["generation"].as_u64().is_some_and(|generation| {
                self.native_generation
                    .is_none_or(|minimum| generation >= minimum)
            })
    }
    fn offer(&mut self, frame: Arc<Frame>) {
        if self.matches(&frame.meta)
            && self.pending.as_ref().is_none_or(|old| {
                (
                    frame.meta["generation"].as_u64(),
                    frame.meta["seq"].as_u64(),
                ) > (old.meta["generation"].as_u64(), old.meta["seq"].as_u64())
            })
        {
            self.pending = Some(frame);
        }
    }
    fn confirm(&mut self, local_generation: u64, native_generation: Option<u64>) -> bool {
        if local_generation != self.local_generation
            || self.target.is_none()
            || native_generation.is_none()
        {
            return false;
        }
        self.native_generation = native_generation;
        if self
            .pending
            .as_ref()
            .is_some_and(|frame| !self.matches(&frame.meta))
        {
            self.pending = None;
        }
        true
    }
    fn take_ready(&mut self) -> Option<Arc<Frame>> {
        self.native_generation?;
        self.pending.take()
    }
    fn accepts_decoded(&self, generation: u64, meta: &Value) -> bool {
        generation == self.local_generation
            && self.native_generation.is_some()
            && self.matches(meta)
    }
}

fn install_system_cjk_font(ctx: &egui::Context) -> Result<PathBuf> {
    let root = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    for file in ["msyh.ttc", "msjh.ttc", "Deng.ttf", "simsun.ttc"] {
        let path = root.join("Fonts").join(file);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mut fonts = egui::FontDefinitions::default();
        let name = "installed-windows-cjk".to_owned();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(egui::FontData::from_owned(bytes)));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
        ctx.set_fonts(fonts);
        return Ok(path);
    }
    anyhow::bail!("No supported installed Windows Chinese font was readable")
}

struct Viewer {
    context: egui::Context,
    runtime: tokio::runtime::Handle,
    address: SocketAddr,
    identity: PathBuf,
    connecting: Option<mpsc::Receiver<Result<Client>>>,
    connect_task: Option<tokio::task::JoinHandle<()>>,
    client: Option<Client>,
    pending: HashMap<u64, (String, Instant, u64)>,
    next_id: u64,
    owner: Ownership,
    windows: Vec<Value>,
    selected: Option<WindowIdentity>,
    mode: String,
    display_id: String,
    text: String,
    input_route: String,
    ctrl_to_command: bool,
    ime_active: bool,
    ime_enabled: bool,
    remote_ime: RemoteIme,
    ordered_input: OrderedInput,
    local_ime: LocalImeGate,
    video_focused: bool,
    candidate_positioned: bool,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<u8>,
    images: ImageSession,
    decoding: Option<(u64, mpsc::Receiver<Result<(Value, egui::ColorImage)>>)>,
    texture: Option<egui::TextureHandle>,
    meta: Option<Value>,
    log: VecDeque<String>,
    status: String,
    was_focused: bool,
}

impl Viewer {
    fn new(
        cc: &eframe::CreationContext<'_>,
        runtime: tokio::runtime::Handle,
        address: SocketAddr,
        identity: PathBuf,
    ) -> Self {
        let mut app = Self {
            context: cc.egui_ctx.clone(),
            runtime,
            address,
            identity,
            connecting: None,
            connect_task: None,
            client: None,
            pending: HashMap::new(),
            next_id: 1,
            owner: Ownership::default(),
            windows: Vec::new(),
            selected: None,
            mode: "window".into(),
            display_id: "1".into(),
            text: String::new(),
            input_route: "session".into(),
            ctrl_to_command: true,
            ime_active: false,
            ime_enabled: false,
            remote_ime: RemoteIme::default(),
            ordered_input: OrderedInput::default(),
            local_ime: LocalImeGate::default(),
            video_focused: false,
            candidate_positioned: false,
            held_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            images: ImageSession::default(),
            decoding: None,
            texture: None,
            meta: None,
            log: VecDeque::new(),
            status: "Connecting…".into(),
            was_focused: true,
        };
        match install_system_cjk_font(&cc.egui_ctx) {
            Ok(path) => app.note(format!("Chinese font fallback: {}", path.display())),
            Err(error) => app.note(format!("Chinese font fallback unavailable: {error:#}")),
        }
        app.connect(&cc.egui_ctx);
        app
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.disconnect();
        self.owner = Ownership::default();
        self.pending.clear();
        self.next_id = 1;
        let (sender, receiver) = mpsc::sync_channel(1);
        self.connecting = Some(receiver);
        let (address, path, ctx) = (self.address, self.identity.clone(), ctx.clone());
        self.status = "Connecting…".into();
        self.connect_task = Some(self.runtime.spawn(async move {
            let result = async {
                let identity = Identity::load(&path)?;
                let wake = ctx.clone();
                Client::connect(address, &identity, Arc::new(move || wake.request_repaint())).await
            }
            .await;
            let _ = sender.send(result);
            ctx.request_repaint();
        }));
    }

    fn disconnect(&mut self) {
        if let Some(task) = self.connect_task.take() {
            task.abort();
        }
        self.connecting = None;
        self.client.take();
        self.clear_ownership();
        self.remote_ime.disconnected();
        self.pending.clear();
        self.reset_images(None);
    }

    fn reset_images(&mut self, target: Option<CaptureTarget>) {
        self.images.begin(target);
        self.meta = None;
        self.texture = None;
        // Keep an already running decode until it finishes, preserving one worker.
        // Its local generation prevents it from restoring the previous image.
    }

    fn note(&mut self, message: impl Into<String>) {
        let message = message.into();
        if self.log.len() == 64 {
            self.log.pop_front();
        }
        self.log.push_back(message);
    }
    fn clear_ownership(&mut self) {
        // The host's native lifecycle barrier cancels the independent IMK
        // session. Do not let a late IME ACK revive a revoked input lease.
        self.abandon_ime("input ownership ended");
        self.owner.revoke();
        self.ime_active = false;
        self.held_keys.clear();
        self.held_buttons.clear();
    }
    fn send(&mut self, mut request: Value) {
        let Some(client) = &self.client else {
            self.status = "Not connected".into();
            return;
        };
        if self.pending.len() >= 128 {
            client.close();
            self.clear_ownership();
            self.status = "Request queue full; disconnected for native release".into();
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        request["id"] = json!(id);
        let op = request["op"].as_str().unwrap_or("").to_owned();
        match client.send(request) {
            Ok(()) => {
                self.pending
                    .insert(id, (op, Instant::now(), self.images.local_generation));
                self.context.request_repaint_after(Duration::from_secs(10));
            }
            Err(error) => {
                self.status = error.to_string();
                self.clear_ownership();
            }
        }
    }
    fn release(&mut self) {
        if self.owner.epoch.is_some() {
            self.send(json!({"op":"release"}));
        }
        self.clear_ownership();
    }

    fn ime_target_pid(&self) -> Option<i64> {
        self.images.target.as_ref().map(|target| target.pid)
    }

    fn pump_ime(&mut self) {
        if self.client.is_some()
            && let Some(request) = self.remote_ime.next_request(self.next_id)
        {
            self.send(request);
        }
    }

    fn cancel_ime(&mut self) {
        if !self.local_ime.input_blocked() {
            self.local_ime.invalidate();
        }
        self.clear_ordered_input("video IME focus/geometry ended");
        self.note_cancelled_commits("video IME focus/geometry ended");
        self.remote_ime.cancel();
        self.pump_ime();
    }

    fn note_cancelled_commits(&mut self, reason: &str) {
        let count = self.remote_ime.unsent_commits();
        if count > 0 {
            self.note(format!("IME: {count} locally confirmed but unsent commit(s) cancelled: {reason}; no replay."));
        }
    }

    fn abandon_ime(&mut self, reason: &str) {
        self.local_ime.invalidate();
        self.clear_ordered_input(reason);
        self.note_cancelled_commits(reason);
        self.remote_ime.forget_transactions();
    }

    fn clear_ordered_input(&mut self, reason: &str) {
        let count = self.ordered_input.clear();
        if count > 0 {
            self.note(format!(
                "IME: cancelled {count} queued input record(s): {reason}; no replay."
            ));
        }
    }

    fn native_keys_pending(&self) -> bool {
        self.pending
            .values()
            .any(|(operation, _, _)| operation == "key")
    }

    fn enqueue_input(&mut self, input: DeferredInput) {
        if let Err(error) = self.ordered_input.push(input) {
            self.ime_failed(error);
        }
    }

    fn physical_input(&mut self, input: DeferredInput) {
        if self.remote_ime.busy() || !self.ordered_input.is_empty() {
            self.enqueue_input(input);
        } else {
            self.apply_input(input);
        }
    }

    fn ime_events(&mut self, events: Vec<egui::ImeEvent>) {
        if !self.ordered_input.is_empty() || self.native_keys_pending() {
            self.enqueue_input(DeferredInput::Ime(events));
        } else {
            self.apply_input(DeferredInput::Ime(events));
        }
    }

    fn apply_input(&mut self, input: DeferredInput) {
        match input {
            DeferredInput::Key {
                code,
                down,
                repeat,
                modifiers,
            } => {
                self.modifiers(modifiers);
                self.key(code, down, repeat);
            }
            DeferredInput::Modifiers(modifiers) => self.modifiers(modifiers),
            DeferredInput::Ime(events) => {
                if let (Some(epoch), Some(pid)) = (self.owner.epoch, self.ime_target_pid())
                    && let Err(error) = self.remote_ime.events(&events, epoch, pid)
                {
                    self.ime_failed(error);
                }
            }
        }
    }

    fn drain_ordered_input(&mut self) {
        // Keys queued after a previous Commit may have introduced modifiers.
        // Release those before the next IME batch, then wait for their receipts.
        if self.ordered_input.next_is_ime() {
            let keys: Vec<_> = self.held_keys.iter().copied().collect();
            for key in keys {
                self.key(key, false, false);
            }
        }
        while let Some(input) = self
            .ordered_input
            .pop_ready(self.remote_ime.busy(), self.native_keys_pending())
        {
            self.apply_input(input);
            if self.ordered_input.next_is_ime() && !self.held_keys.is_empty() {
                let keys: Vec<_> = self.held_keys.iter().copied().collect();
                for key in keys {
                    self.key(key, false, false);
                }
            }
        }
    }

    fn ime_failed(&mut self, error: anyhow::Error) {
        // A lost/rejected commit has no replay-safe interpretation. EOF asks
        // the service to cancel its own marked text and the bridge to release.
        self.disconnect();
        self.ime_enabled = false;
        self.status = format!("IME stopped; disconnected without replay: {error:#}");
        self.note(self.status.clone());
    }
    fn key(&mut self, code: u16, down: bool, repeat: bool) {
        let Some(epoch) = self.owner.epoch else {
            return;
        };
        if down {
            // Auto-repeat must belong to a down observed in this input lease.
            // Do not turn a held physical key into a new down after focus/lease loss.
            if repeat && !self.held_keys.contains(&code) {
                return;
            }
            if !repeat && !self.held_keys.insert(code) {
                return;
            }
        } else if !self.held_keys.remove(&code) {
            return;
        }
        self.send(
            json!({"op":"key","keycodeMac":code,"down":down,"repeat":down && repeat,"epoch":epoch}),
        );
    }
    fn modifiers(&mut self, modifiers: Modifiers) {
        for (code, down) in [
            (56, modifiers.shift),
            (58, modifiers.alt),
            (55, modifiers.ctrl && self.ctrl_to_command),
            (59, modifiers.ctrl && !self.ctrl_to_command),
        ] {
            self.key(code, down, false);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(result) = self.connecting.as_ref().and_then(|r| r.try_recv().ok()) {
            self.connecting = None;
            self.connect_task.take();
            match result {
                Ok(client) => {
                    self.client = Some(client);
                    self.status = "Connected; select a target".into();
                    self.send(json!({"op":"list"}));
                    self.send(json!({"op":"status"}));
                    self.send(json!({"op":"ime_status"}));
                }
                Err(error) => self.status = format!("Connect failed: {error:#}"),
            }
        }
        let mut events = Vec::new();
        let mut unsupported_codec = None;
        if let Some(client) = &mut self.client {
            for _ in 0..128 {
                match client.events.try_recv() {
                    Ok(event) => events.push(event),
                    Err(_) => break,
                }
            }
            if !client.events.is_empty() {
                ctx.request_repaint();
            }
            if client.frames.has_changed().unwrap_or(false) {
                if let Some(frame) = client.frames.borrow_and_update().clone() {
                    if frame.codec() == "jpeg" {
                        self.images.offer(frame);
                    } else {
                        unsupported_codec = Some(frame.codec().to_owned());
                    }
                }
            }
        }
        if let Some(codec) = unsupported_codec {
            self.disconnect();
            self.status =
                format!("This JPEG/IME viewer does not support {codec}; use the video command");
            self.note(self.status.clone());
            return;
        }
        for event in events {
            println!("{event}");
            if event["event"] == "link_closed" {
                self.status = format!("Disconnected: {}", event["reason"]);
                self.client.take();
                self.clear_ownership();
                self.remote_ime.disconnected();
                self.pending.clear();
                self.reset_images(None);
            }
            // Native input events report ownership truth; a receipt is not app delivery.
            if let Some(generation) = event["control_generation"]
                .as_u64()
                .or_else(|| event["result"]["control_generation"].as_u64())
            {
                if self.owner.generation.is_some_and(|old| old != generation) {
                    self.clear_ownership();
                }
                self.owner.observe(generation);
            }
            if event["event"].as_str().is_some_and(|s| {
                !s.starts_with("ime_") && (s.contains("released") || s.contains("invalidated"))
            }) || event["owned"] == false
            {
                self.clear_ownership();
            }
            if let Some(id) = event["id"].as_u64()
                && let Err(error) = self.remote_ime.reply(id, &event)
            {
                self.ime_failed(error);
                break;
            }
            let context_identity = |context: &Value| {
                (
                    context["context_generation"].as_u64(),
                    context["pid"].as_i64(),
                    context["available"].as_bool(),
                )
            };
            let previous_context = context_identity(&self.remote_ime.context);
            self.remote_ime.observe(&event);
            self.remote_ime.observe(&event["result"]);
            if previous_context != context_identity(&self.remote_ime.context) {
                self.local_ime.invalidate();
                self.clear_ordered_input("IMK context generation changed");
            }
            if let Some(id) = event["id"].as_u64()
                && let Some((op, _, image_generation)) = self.pending.remove(&id)
            {
                if event["ok"] == true {
                    match op.as_str() {
                        "list" => {
                            self.windows = event["result"]["windows"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                            self.selected = retained_selection(self.selected, &self.windows);
                        }
                        "claim" => {
                            if let Some(epoch) = event["result"]["epoch"].as_u64() {
                                if !self.owner.claim_reply(epoch) {
                                    self.send(json!({"op":"release"}));
                                }
                                self.status = format!("Remote input epoch: {:?}", self.owner.epoch);
                            } else {
                                self.owner.claim_failed();
                                self.send(json!({"op":"release"}));
                            }
                        }
                        "release" | "detach" | "switch_out" => {
                            self.clear_ownership();
                            self.status = "Remote input released".into();
                        }
                        "attach" => {
                            if self
                                .images
                                .confirm(image_generation, event["result"]["generation"].as_u64())
                            {
                                self.clear_ownership();
                                self.status = "Attached; Claim control, then Activate".into();
                                self.send(json!({"op":"status"}));
                            } else if image_generation == self.images.local_generation {
                                self.reset_images(None);
                                self.status =
                                    "Attach reply lacks capture generation; image blocked".into();
                            }
                        }
                        _ => (),
                    }
                } else {
                    self.status = format!("{op} rejected: {}", event["error"]);
                    if op == "claim" {
                        self.owner.claim_failed();
                    }
                    if op == "attach" && image_generation == self.images.local_generation {
                        self.reset_images(None);
                    }
                    if matches!(op.as_str(), "key" | "pointer" | "scroll" | "text") {
                        self.release();
                    }
                }
            }
            self.note(event.to_string());
        }
        // A deadline wake is only armed while requests await a reply.
        if let Some(oldest) = self.pending.values().map(|(_, at, _)| *at).min() {
            let left = Duration::from_secs(10).saturating_sub(oldest.elapsed());
            if left.is_zero() {
                self.client.take();
                self.clear_ownership();
                self.remote_ime.disconnected();
                self.pending.clear();
                self.reset_images(None);
                self.status =
                    "Control reply deadline expired; disconnected for native release".into();
            } else {
                ctx.request_repaint_after(left);
            }
        }
        if let Some((generation, result)) =
            self.decoding.as_ref().and_then(|(generation, receiver)| {
                receiver.try_recv().ok().map(|result| (*generation, result))
            })
        {
            self.decoding = None;
            match result {
                Ok((meta, image)) => {
                    if self.images.accepts_decoded(generation, &meta) {
                        if let Some(texture) = &mut self.texture {
                            texture.set(image, egui::TextureOptions::LINEAR);
                        } else {
                            self.texture = Some(ctx.load_texture(
                                "remote-jpeg",
                                image,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                        self.meta = Some(meta);
                    }
                }
                Err(error) => self.note(format!("JPEG rejected: {error:#}")),
            }
        }
        if self.decoding.is_none()
            && let Some(frame) = self.images.take_ready()
        {
            let (sender, receiver) = mpsc::sync_channel(1);
            self.decoding = Some((self.images.local_generation, receiver));
            let ctx = ctx.clone();
            self.runtime.spawn_blocking(move || {
                let result = decode(&frame).map(|image| (frame.meta.clone(), image));
                let _ = sender.send(result);
                ctx.request_repaint();
            });
        }
    }

    fn pointer(&mut self, action: &str, button: u8, point: [f64; 2]) {
        let (Some(epoch), Some(meta)) = (self.owner.epoch, &self.meta) else {
            return;
        };
        self.send(json!({"op":"pointer","action":action,"button":button,"epoch":epoch,"mapping_id":meta["mapping_id"],"x":point[0],"y":point[1]}));
    }

    fn image_events(&mut self, ctx: &egui::Context, response: &egui::Response) {
        let events = ctx.input(|i| i.events.clone());
        let size = self
            .meta
            .as_ref()
            .map(|m| {
                [
                    m["width"].as_u64().unwrap_or(0) as u32,
                    m["height"].as_u64().unwrap_or(0) as u32,
                ]
            })
            .unwrap_or([0, 0]);
        let mut focused = response.has_focus();
        if focused {
            ctx.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                )
            });
        }
        let ime_this_frame = events.iter().any(|e| matches!(e, Event::Ime(_)));
        for event in &events {
            if let Event::Ime(ime) = event {
                self.ime_active = !matches!(ime, egui::ImeEvent::Disabled);
            }
        }
        let candidate = self
            .meta
            .as_ref()
            .and_then(|meta| self.remote_ime.candidate_rect(meta, response.rect));
        let native_ime_allowed = self.ime_enabled
            && focused
            && candidate.is_some()
            && self
                .remote_ime
                .available(self.owner.epoch, self.ime_target_pid());
        if focused && self.ime_enabled && ime_this_frame {
            let keys: Vec<_> = self.held_keys.iter().copied().collect();
            for key in keys {
                self.key(key, false, false);
            }
            let ime_events: Vec<_> = events
                .iter()
                .filter_map(|event| {
                    if let Event::Ime(event) = event {
                        Some(event.clone())
                    } else {
                        None
                    }
                })
                .collect();
            let accepted = self.local_ime.filter(&ime_events);
            if accepted.len() < ime_events.len()
                && ime_events.iter().any(|event| {
                    matches!(
                        event,
                        egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_)
                    )
                })
            {
                self.note("IME: discarded old local composition events; waiting for a fresh Enabled boundary.");
            }
            if native_ime_allowed && !accepted.is_empty() {
                self.ime_events(accepted);
            }
        }
        for event in events.iter().cloned() {
            match event {
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    let Some(button) = mouse_button(button) else {
                        continue;
                    };
                    if pressed && response.rect.contains(pos) {
                        response.request_focus();
                        focused = true;
                        // Pointer-down can change the IMK text context. The
                        // host awaits its IME cancel barrier before native input.
                        self.abandon_ime("pointer-down may change remote text focus");
                        self.modifiers(modifiers);
                        if self.owner.epoch.is_some()
                            && let Some(point) = image_point(pos, response.rect, size, false)
                        {
                            self.held_buttons.insert(button);
                            self.pointer("down", button, point);
                        }
                    } else if !pressed && self.held_buttons.remove(&button) {
                        if let Some(point) = image_point(pos, response.rect, size, true) {
                            self.pointer("up", button, point);
                        } else {
                            self.release();
                        }
                    }
                }
                Event::PointerMoved(pos) if focused || !self.held_buttons.is_empty() => {
                    if let Some(point) =
                        image_point(pos, response.rect, size, !self.held_buttons.is_empty())
                    {
                        self.pointer(
                            "move",
                            self.held_buttons.first().copied().unwrap_or(0),
                            point,
                        );
                    }
                }
                Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                } if response.hovered() && self.owner.epoch.is_some() => {
                    self.modifiers(modifiers);
                    if let Some(pos) = ctx.input(|i| i.pointer.hover_pos())
                        && let Some(point) = image_point(pos, response.rect, size, false)
                    {
                        let factor = match unit {
                            egui::MouseWheelUnit::Point => 1.0,
                            egui::MouseWheelUnit::Line => 40.0,
                            egui::MouseWheelUnit::Page => size[1] as f32,
                        };
                        self.send(json!({"op":"scroll","epoch":self.owner.epoch,"mapping_id":self.meta.as_ref().unwrap()["mapping_id"],"x":point[0],"y":point[1],"dx":(delta.x*factor).clamp(-1000.0,1000.0),"dy":(delta.y*factor).clamp(-1000.0,1000.0)}));
                    }
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed: false,
                    modifiers,
                    ..
                } => {
                    if let Some(code) = mac_key(physical_key.unwrap_or(key)) {
                        if self.ime_active
                            || ime_this_frame
                            || !focused
                            || self.ime_enabled && self.local_ime.input_blocked()
                        {
                            match self.ordered_input.complete_queued_key(code, modifiers) {
                                Ok(true) => continue,
                                Ok(false) => (),
                                Err(error) => {
                                    self.ime_failed(error);
                                    return;
                                }
                            }
                            self.key(code, false, false);
                        } else {
                            self.physical_input(DeferredInput::Key {
                                code,
                                down: false,
                                repeat: false,
                                modifiers,
                            });
                        }
                    }
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers,
                } if focused
                    && !self.ime_active
                    && !ime_this_frame
                    && !(self.ime_enabled && self.local_ime.input_blocked()) =>
                {
                    if let Some(code) = mac_key(physical_key.unwrap_or(key)) {
                        self.physical_input(DeferredInput::Key {
                            code,
                            down: pressed,
                            repeat,
                            modifiers,
                        });
                    }
                }
                Event::Copy | Event::Cut | Event::Paste(_)
                    if focused
                        && !self.ime_active
                        && !ime_this_frame
                        && !(self.ime_enabled && self.local_ime.input_blocked()) =>
                {
                    let key = match event {
                        Event::Copy => Key::C,
                        Event::Cut => Key::X,
                        _ => Key::V,
                    };
                    if !events
                        .iter()
                        .any(|e| matches!(e, Event::Key { key: k, pressed: true, .. } if *k == key))
                    {
                        let code = mac_key(key).unwrap();
                        let modifiers = ctx.input(|i| i.modifiers);
                        self.physical_input(DeferredInput::Key {
                            code,
                            down: true,
                            repeat: false,
                            modifiers,
                        });
                        self.physical_input(DeferredInput::Key {
                            code,
                            down: false,
                            repeat: false,
                            modifiers,
                        });
                    }
                }
                // Committed IME is handled only by the transaction path above.
                // Text is never also sent through CGEvent/Send Text.
                _ => (),
            }
        }
        if focused
            && !self.ime_active
            && !ime_this_frame
            && !(self.ime_enabled && self.local_ime.input_blocked())
        {
            self.physical_input(DeferredInput::Modifiers(ctx.input(|i| i.modifiers)));
        }
        if response.lost_focus() && !self.held_keys.is_empty() {
            let keys: Vec<_> = self.held_keys.iter().copied().collect();
            for key in keys {
                self.key(key, false, false);
            }
        }
        self.video_focused = focused && !response.lost_focus();
        self.candidate_positioned = self.video_focused
            && self.ime_enabled
            && self
                .remote_ime
                .available(self.owner.epoch, self.ime_target_pid())
            && candidate.is_some()
            && self.local_ime.output_allowed();
        if self.candidate_positioned {
            let rect = candidate.unwrap();
            // egui-winit 0.31 positions the native candidate from `rect` (not
            // cursor_rect), and converts viewport points to physical pixels.
            // This is an IMK composition-start anchor, not an end caret.
            ctx.output_mut(|output| {
                output.ime = Some(egui::output::IMEOutput {
                    rect,
                    cursor_rect: rect,
                })
            });
        }
    }
}

impl eframe::App for Viewer {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if self.was_focused && !focused {
            self.release();
            self.status = "Local focus lost; input released".into();
        }
        self.was_focused = focused;
        egui::TopBottomPanel::top("controls").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Mac JPEG lab");
                ui.label(self.address.to_string());
                if ui.button("Reconnect").clicked() { self.connect(ctx); }
                if ui.button("List windows").clicked() { self.send(json!({"op":"list"})); }
                if ui.button("Status").clicked() { self.send(json!({"op":"status"})); self.send(json!({"op":"ime_status"})); }
                if ui.button("Disconnect").clicked() { self.disconnect(); self.status = "Disconnected".into(); }
            });
            ui.horizontal(|ui| {
                if ui.add_enabled(self.owner.epoch.is_some(), egui::Button::new("Activate")).clicked() { self.send(json!({"op":"activate","epoch":self.owner.epoch})); }
                if ui.add_enabled(self.owner.can_claim() && self.images.native_generation.is_some(), egui::Button::new("Claim control")).clicked() {
                    if let Some(generation) = self.owner.begin_claim() { self.send(json!({"op":"claim","control_generation":generation,"input_route":self.input_route})); }
                }
                if ui.button("Release").clicked() { self.release(); }
                if ui.add_enabled(self.owner.epoch.is_some(), egui::Button::new("Switch out to Mac")).clicked() {
                    self.send(json!({"op":"switch_out","epoch":self.owner.epoch})); self.clear_ownership();
                }
                if ui.button("Detach").clicked() { self.release(); self.reset_images(None); self.send(json!({"op":"detach"})); }
                let old = self.ctrl_to_command;
                ui.checkbox(&mut self.ctrl_to_command, "Ctrl → Mac Cmd");
                if old != self.ctrl_to_command { self.release(); }
            });
            ui.horizontal(|ui| {
                let previous = self.input_route.clone();
                egui::ComboBox::from_label("Input route")
                    .selected_text(if self.input_route == "session" { "Foreground session" } else { "PID experiment" })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.input_route, "session".into(), "Foreground session");
                        ui.selectable_value(&mut self.input_route, "pid".into(), "PID experiment");
                    });
                if previous != self.input_route {
                    self.release();
                    self.status = "Input route changed; Claim again explicitly".into();
                }
                if self.input_route == "session" {
                    ui.small("Moves the Mac's global pointer; exclusive foreground APP control.");
                } else {
                    ui.small("PID delivery experiment; mouse effect is not established.");
                }
            });
            ui.label(&self.status);
            ui.horizontal(|ui| {
                let available = self.remote_ime.available(self.owner.epoch, self.ime_target_pid());
                let previous = self.ime_enabled;
                ui.add_enabled(available || self.ime_enabled, egui::Checkbox::new(&mut self.ime_enabled, "Native IME experiment"));
                if previous != self.ime_enabled { self.local_ime.invalidate(); if !self.ime_enabled { self.cancel_ime(); } }
                if ui.button("Refresh IME context").clicked() { self.send(json!({"op":"ime_status"})); }
                ui.small(format!("context {} / pid {} / available {}", self.remote_ime.context["context_generation"], self.remote_ime.context["pid"], self.remote_ime.context["available"]));
            });
            if self.ime_enabled {
                ui.small("Click video to use Windows candidates with Mac marked text. Preedit selection is fixed at its end; clause attributes are not forwarded.");
                ui.small(if self.candidate_positioned { "Windows candidates are anchored at the Mac composition start (insertion point before composition), not the end caret." } else { "Remote IME waits for video focus, control, matching target context and an on-image composition anchor." });
                if self.local_ime.input_blocked() { ui.small("Start a new Windows IME composition; previous composition input is isolated after focus/control change."); }
            }
            ui.small("Click video to direct physical US-key positions. Ctrl maps to Cmd when checked, otherwise Control; Alt → Option; Shift → Shift. Claim is explicit.");
        });
        egui::SidePanel::left("windows").default_width(230.0).show(ctx, |ui| {
            ui.heading("Capture target");
            egui::ComboBox::from_label("Mode").selected_text(&self.mode).show_ui(ui, |ui| {
                for mode in ["window","app","desktop"] { ui.selectable_value(&mut self.mode, mode.into(), mode); }
            });
            ui.horizontal(|ui| { ui.label("Display ID"); ui.text_edit_singleline(&mut self.display_id); });
            egui::ScrollArea::vertical().max_height(270.0).show(ui, |ui| {
                for window in &self.windows {
                    let title = window["title"].as_str().unwrap_or("untitled");
                    let label = format!("{} / {}  {title}", window["pid"], window["id"]);
                    if let Some(identity) = WindowIdentity::from_window(window) {
                        if ui.selectable_label(self.selected == Some(identity), label).clicked() { self.selected = Some(identity); }
                    }
                }
            });
            if ui.button("Attach selected target").clicked() {
                let selected = self.selected.and_then(|identity| self.windows.iter().find(|window| WindowIdentity::from_window(window) == Some(identity)));
                let request = if self.mode == "desktop" {
                    self.display_id.parse::<u32>().ok().and_then(|id| selected.map(|w| json!({"op":"attach","mode":"desktop","pid":w["pid"],"display_id":id})))
                } else {
                    selected.map(|w| json!({"op":"attach","mode":self.mode,"pid":w["pid"],"window_id":w["id"]}))
                };
                if let Some(request) = request {
                    self.release();
                    self.reset_images(CaptureTarget::from_request(&request));
                    self.send(request);
                } else { self.status = "Select a window or valid display ID".into(); }
            }
            ui.separator();
            ui.label("Committed text test");
            ui.small("Use the local IME here, then Send Text. This tests committed Unicode, not IME redirection.");
            ui.add(egui::TextEdit::multiline(&mut self.text).desired_rows(4));
            let units = self.text.encode_utf16().count();
            ui.label(format!("{units} / 64 UTF-16 units"));
            if ui.add_enabled((1..=64).contains(&units) && self.owner.epoch.is_some(), egui::Button::new("Send Text")).clicked() {
                if let Some(epoch) = self.owner.epoch { self.send(json!({"op":"text","epoch":epoch,"text":self.text})); }
            }
            if units == 0 { ui.small("Enter text to submit."); }
            else if units > 64 { ui.small("Text exceeds 64 UTF-16 units; shorten it before sending."); }
            else if self.owner.epoch.is_none() { ui.small("Claim control before Send Text."); }
            ui.separator();
            ui.small("Scroll: line = 40 pixels; page = image height. Full JPEG frames are an interaction test, not codec/performance validation.");
        });
        egui::TopBottomPanel::bottom("events")
            .resizable(true)
            .default_height(130.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.log {
                            ui.monospace(line);
                        }
                    });
            });
        self.video_focused = false;
        self.candidate_positioned = false;
        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(texture) = &self.texture {
                if let Some(meta) = &self.meta {
                    ui.label(format!(
                        "{} × {}  seq {}  mapping {}  scale {}",
                        meta["width"],
                        meta["height"],
                        meta["seq"],
                        meta["mapping_id"],
                        meta["scale_factor"]
                    ));
                }
                let available = ui.available_size();
                let size = texture.size_vec2();
                let ratio = (available.x / size.x).min(available.y / size.y).max(0.01);
                let response = ui.add(
                    egui::Image::new((texture.id(), size))
                        .fit_to_exact_size(size * ratio)
                        .sense(egui::Sense::click_and_drag()),
                );
                if focused {
                    self.image_events(ctx, &response);
                }
            } else {
                ui.label("Select a target and attach to receive its image.");
            }
        });
        if !self.candidate_positioned && (self.remote_ime.busy() || !self.ordered_input.is_empty())
        {
            self.cancel_ime();
        }
        if !self.video_focused {
            self.ime_active = false;
            self.local_ime.focus_lost();
        }
        if self.video_focused && self.owner.epoch.is_some() {
            self.drain_ordered_input();
        }
        self.pump_ime();
        if self.local_ime.finish_pass() {
            ctx.request_repaint();
        }
    }
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.release();
        self.disconnect();
    }
}

fn decode(frame: &Frame) -> Result<egui::ColorImage> {
    ensure!(
        frame.codec() == "jpeg",
        "JPEG viewer cannot decode {}",
        frame.codec()
    );
    let decoder = image::codecs::jpeg::JpegDecoder::new(Cursor::new(&frame.payload))?;
    let (width, height) = decoder.dimensions();
    ensure!(
        [width, height] == frame.dimensions()
            && u64::from(width) * u64::from(height) <= crate::framing::MAX_PIXELS,
        "JPEG dimensions differ from metadata"
    );
    let pixels = image::DynamicImage::from_decoder(decoder)?.into_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        pixels.as_raw(),
    ))
}

fn mouse_button(button: PointerButton) -> Option<u8> {
    match button {
        PointerButton::Primary => Some(0),
        PointerButton::Secondary => Some(1),
        PointerButton::Middle => Some(2),
        _ => None,
    }
}

pub fn image_point(point: Pos2, rect: Rect, size: [u32; 2], clamp: bool) -> Option<[f64; 2]> {
    if rect.width() <= 0.0
        || rect.height() <= 0.0
        || size.contains(&0)
        || (!clamp && !rect.contains(point))
    {
        return None;
    }
    let relative = (point - rect.min) / rect.size();
    Some([
        (f64::from(relative.x) * f64::from(size[0])).clamp(0.0, f64::from(size[0] - 1)),
        (f64::from(relative.y) * f64::from(size[1])).clamp(0.0, f64::from(size[1] - 1)),
    ])
}

fn mac_key(key: Key) -> Option<u16> {
    Some(match key {
        Key::A => 0,
        Key::S => 1,
        Key::D => 2,
        Key::F => 3,
        Key::H => 4,
        Key::G => 5,
        Key::Z => 6,
        Key::X => 7,
        Key::C => 8,
        Key::V => 9,
        Key::B => 11,
        Key::Q => 12,
        Key::W => 13,
        Key::E => 14,
        Key::R => 15,
        Key::Y => 16,
        Key::T => 17,
        Key::Num1 => 18,
        Key::Num2 => 19,
        Key::Num3 => 20,
        Key::Num4 => 21,
        Key::Num6 => 22,
        Key::Num5 => 23,
        Key::Equals | Key::Plus => 24,
        Key::Num9 => 25,
        Key::Num7 => 26,
        Key::Minus => 27,
        Key::Num8 => 28,
        Key::Num0 => 29,
        Key::CloseBracket => 30,
        Key::O => 31,
        Key::U => 32,
        Key::OpenBracket => 33,
        Key::I => 34,
        Key::P => 35,
        Key::Enter => 36,
        Key::L => 37,
        Key::J => 38,
        Key::Quote => 39,
        Key::K => 40,
        Key::Semicolon => 41,
        Key::Backslash => 42,
        Key::Comma => 43,
        Key::Slash => 44,
        Key::N => 45,
        Key::M => 46,
        Key::Period => 47,
        Key::Tab => 48,
        Key::Space => 49,
        Key::Backtick => 50,
        Key::Backspace => 51,
        Key::Escape => 53,
        Key::F1 => 122,
        Key::F2 => 120,
        Key::F3 => 99,
        Key::F4 => 118,
        Key::F5 => 96,
        Key::F6 => 97,
        Key::F7 => 98,
        Key::F8 => 100,
        Key::F9 => 101,
        Key::F10 => 109,
        Key::F11 => 103,
        Key::F12 => 111,
        Key::Home => 115,
        Key::PageUp => 116,
        Key::Delete => 117,
        Key::End => 119,
        Key::PageDown => 121,
        Key::ArrowLeft => 123,
        Key::ArrowRight => 124,
        Key::ArrowDown => 125,
        Key::ArrowUp => 126,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(pid: i64, window_id: u64) -> CaptureTarget {
        CaptureTarget {
            pid,
            mode: "window".into(),
            window_id: Some(window_id),
            display_id: None,
        }
    }

    fn frame(pid: i64, window_id: u64, generation: u64, seq: u64) -> Arc<Frame> {
        Arc::new(Frame {
            meta: json!({"pid":pid,"window_id":window_id,"mode":"window","generation":generation,"seq":seq}),
            payload: Vec::new(),
        })
    }

    #[test]
    fn first_frame_before_attach_ack_survives_and_old_decode_cannot_return() {
        let mut images = ImageSession::default();
        images.begin(Some(target(1, 10)));
        let old_local_generation = images.local_generation;
        assert!(images.confirm(old_local_generation, Some(2)));
        let old_frame = frame(1, 10, 2, 1);
        images.offer(old_frame.clone());
        assert!(images.take_ready().is_some()); // A decode is now in flight.

        images.begin(Some(target(2, 20)));
        let current = images.local_generation;
        let first = frame(2, 20, 4, 2);
        images.offer(first.clone()); // Media wins the race with the control ACK.
        assert!(images.take_ready().is_none());
        assert!(!images.accepts_decoded(old_local_generation, &old_frame.meta));
        assert!(images.confirm(current, Some(4)));
        assert!(Arc::ptr_eq(&images.take_ready().unwrap(), &first));
        assert!(images.accepts_decoded(current, &first.meta));
    }

    #[test]
    fn reattach_same_window_and_detach_reject_delayed_frames_and_acks() {
        let mut images = ImageSession::default();
        images.begin(Some(target(1, 10)));
        let old = images.local_generation;
        assert!(images.confirm(old, Some(2)));
        images.begin(Some(target(1, 10)));
        let current = images.local_generation;
        images.offer(frame(1, 10, 2, 8)); // Old target has the same PID/window.
        assert!(!images.confirm(old, Some(2)));
        assert!(images.confirm(current, Some(4)));
        assert!(images.take_ready().is_none());
        images.offer(frame(1, 10, 4, 9));
        images.offer(frame(1, 10, 2, 10)); // Later arrival cannot replace new generation.
        images.offer(frame(2, 10, 4, 11)); // Reused window ID with a different PID.
        let accepted = images.take_ready().unwrap();
        assert_eq!(accepted.meta["seq"], 9);
        images.begin(None);
        images.offer(accepted.clone());
        assert!(!images.confirm(current, Some(4)));
        assert!(!images.accepts_decoded(current, &accepted.meta));
        assert!(images.take_ready().is_none());
    }

    #[test]
    fn refresh_preserves_identity_across_reorder_and_clears_reused_window_id() {
        let selected = Some(WindowIdentity { pid: 1, id: 10 });
        assert_eq!(
            retained_selection(
                selected,
                &[json!({"pid":2,"id":20}), json!({"pid":1,"id":10})]
            ),
            selected
        );
        assert_eq!(
            retained_selection(selected, &[json!({"pid":2,"id":10})]),
            None
        );
        assert_eq!(retained_selection(selected, &[]), None);
    }

    #[test]
    fn installed_system_font_supports_chinese_when_available() {
        let context = egui::Context::default();
        let Ok(path) = install_system_cjk_font(&context) else {
            eprintln!(
                "No installed CJK font on this test machine; font availability check skipped"
            );
            return;
        };
        eprintln!("Testing installed CJK font: {}", path.display());
        // Headless egui pass: no native window, network connection, or GUI process.
        let _ = context.run(egui::RawInput::default(), |ctx| {
            ctx.fonts(|fonts| {
                for font in [
                    egui::FontId::proportional(16.0),
                    egui::FontId::monospace(16.0),
                ] {
                    assert!(fonts.has_glyphs(&font, "中文测试"));
                }
            });
        });
    }

    #[test]
    fn image_mapping_uses_presented_pixel_dimensions_and_clamps_drag_release() {
        let rect = Rect::from_min_size(Pos2::new(20.0, 80.0), egui::vec2(700.0, 508.0));
        assert_eq!(
            image_point(Pos2::new(370.0, 334.0), rect, [1400, 1016], false),
            Some([700.0, 508.0])
        );
        assert_eq!(
            image_point(Pos2::new(370.0, 334.0), rect, [700, 508], false),
            Some([350.0, 254.0])
        );
        assert_eq!(
            image_point(Pos2::new(0.0, 0.0), rect, [1400, 1016], false),
            None
        );
        assert_eq!(
            image_point(Pos2::new(800.0, 700.0), rect, [1400, 1016], true),
            Some([1399.0, 1015.0])
        );
    }
}
