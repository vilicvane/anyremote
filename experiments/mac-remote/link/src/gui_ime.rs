//! Windows candidate UI with one acknowledged remote composition operation at a time.
use anyhow::{Result, bail, ensure};
use eframe::egui::{ImeEvent, Modifiers, Pos2, Rect};
use serde_json::{Value, json};
use std::collections::VecDeque;

const MAX_TRANSACTIONS: usize = 8;
const MAX_TEXT_UNITS: usize = 4096;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LocalPhase {
    #[default]
    Open,
    AwaitDisabled,
    AwaitEnabled,
}

/// Remote context generations cannot identify a still-running Windows IME
/// composition. Require an independent local end/start boundary after revoke.
#[derive(Default)]
pub(super) struct LocalImeGate {
    phase: LocalPhase,
    active: bool,
    disable_pass: bool,
}

impl LocalImeGate {
    pub fn invalidate(&mut self) {
        self.phase = if self.active {
            LocalPhase::AwaitDisabled
        } else {
            LocalPhase::AwaitEnabled
        };
        self.disable_pass = true;
    }
    pub fn focus_lost(&mut self) {
        self.active = false;
        self.phase = LocalPhase::AwaitEnabled;
    }
    pub fn output_allowed(&self) -> bool {
        !self.disable_pass && self.phase != LocalPhase::AwaitDisabled
    }
    pub fn input_blocked(&self) -> bool {
        self.phase != LocalPhase::Open
    }
    pub fn finish_pass(&mut self) -> bool {
        let needs_next_pass = self.disable_pass;
        self.disable_pass = false;
        needs_next_pass
    }
    pub fn filter(&mut self, events: &[ImeEvent]) -> Vec<ImeEvent> {
        let mut accepted = Vec::new();
        for event in events {
            match event {
                ImeEvent::Disabled => {
                    self.active = false;
                    if self.phase == LocalPhase::AwaitDisabled {
                        self.phase = LocalPhase::AwaitEnabled;
                    }
                    if self.phase == LocalPhase::Open {
                        accepted.push(event.clone());
                    }
                }
                ImeEvent::Enabled => {
                    if self.phase == LocalPhase::AwaitDisabled || self.disable_pass {
                        continue;
                    }
                    self.phase = LocalPhase::Open;
                    self.active = true;
                    accepted.push(event.clone());
                }
                ImeEvent::Preedit(_) | ImeEvent::Commit(_) => {
                    if self.phase == LocalPhase::Open && !self.disable_pass {
                        self.active = true;
                        accepted.push(event.clone());
                    }
                }
            }
        }
        accepted
    }
}

#[derive(Clone, Debug)]
pub(super) enum DeferredInput {
    Key {
        code: u16,
        down: bool,
        repeat: bool,
        modifiers: Modifiers,
    },
    Modifiers(Modifiers),
    Ime(Vec<ImeEvent>),
}

/// Preserve the physical keys following a local Commit until its remote ACK.
/// New IME batches also stay behind these keys; the GUI waits for native key
/// receipts before sending the next IME batch (receipts are not delivery ACKs).
#[derive(Default)]
pub(super) struct OrderedInput {
    queue: VecDeque<DeferredInput>,
}

impl OrderedInput {
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn clear(&mut self) -> usize {
        let count = self.queue.len();
        self.queue.clear();
        count
    }
    pub fn next_is_ime(&self) -> bool {
        matches!(self.queue.front(), Some(DeferredInput::Ime(_)))
    }
    pub fn complete_queued_key(&mut self, keycode: u16, modifiers: Modifiers) -> Result<bool> {
        let Some(down) = self.queue.iter().rposition(|input| matches!(input, DeferredInput::Key { code, down: true, .. } if *code == keycode)) else { return Ok(false); };
        if self.queue.iter().skip(down + 1).any(|input| matches!(input, DeferredInput::Key { code, down: false, .. } if *code == keycode)) {
            return Ok(false);
        }
        ensure!(
            self.queue.len() < 64,
            "IME/key ordering queue full while pairing UP; disconnect to release"
        );
        // Complete the physical gesture in the raw segment that owns its
        // DOWN. A later IME batch must not strand that gesture across Begin.
        let before_ime = self
            .queue
            .iter()
            .enumerate()
            .skip(down + 1)
            .find_map(|(index, input)| matches!(input, DeferredInput::Ime(_)).then_some(index))
            .unwrap_or(self.queue.len());
        self.queue.insert(
            before_ime,
            DeferredInput::Key {
                code: keycode,
                down: false,
                repeat: false,
                modifiers,
            },
        );
        Ok(true)
    }
    pub fn push(&mut self, input: DeferredInput) -> Result<()> {
        if let DeferredInput::Ime(events) = &input {
            ensure!(events.len() <= 64, "IME event batch exceeds 64 records");
            for event in events {
                if let ImeEvent::Preedit(text) | ImeEvent::Commit(text) = event {
                    ensure!(
                        text.encode_utf16().count() <= MAX_TEXT_UNITS,
                        "IME event exceeds 4096 UTF-16 units"
                    );
                }
            }
        }
        if matches!(input, DeferredInput::Modifiers(_))
            && matches!(self.queue.back(), Some(DeferredInput::Modifiers(_)))
        {
            *self.queue.back_mut().unwrap() = input;
            return Ok(());
        }
        ensure!(
            self.queue.len() < 64,
            "IME/key ordering queue full; input was not silently dropped"
        );
        self.queue.push_back(input);
        Ok(())
    }
    pub fn pop_ready(
        &mut self,
        ime_busy: bool,
        native_keys_pending: bool,
    ) -> Option<DeferredInput> {
        let next_is_ime = self.next_is_ime();
        // Update/Commit must progress while their transaction is busy; only
        // physical input waits for its terminal ACK.
        if (next_is_ime && native_keys_pending) || (!next_is_ime && ime_busy) {
            return None;
        }
        self.queue.pop_front()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    epoch: u64,
    generation: u64,
    pid: i64,
}

#[derive(Debug)]
enum Terminal {
    Commit(String),
    Cancel,
}

struct Composition {
    id: String,
    binding: Binding,
    begun: bool,
    next_sequence: u64,
    update: Option<String>,
    terminal: Option<Terminal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Begin,
    Update,
    Commit,
    Cancel,
}

#[derive(Default)]
pub(super) struct RemoteIme {
    pub context: Value,
    queue: VecDeque<Composition>,
    in_flight: Option<(u64, Operation)>,
    serial: u64,
    /// A local IME can be enabled without having a marked composition yet.
    pub composing: bool,
}

impl RemoteIme {
    pub fn observe(&mut self, value: &Value) {
        let Some(generation) = value["context_generation"].as_u64() else {
            return;
        };
        if !value["available"].is_boolean() {
            // Lifecycle notifications carry generation without the full
            // context. Invalidate immediately, but never treat that payload
            // as an available text-client snapshot.
            if self.context["context_generation"].as_u64() != Some(generation) {
                self.disconnected();
            }
            return;
        }
        self.context = value.clone();
        if self.queue.front().is_some_and(|transaction| {
            self.binding(
                Some(transaction.binding.epoch),
                Some(transaction.binding.pid),
            ) != Some(transaction.binding)
        }) {
            // The service has already invalidated the old context. Its late ACK
            // cannot make a new transaction or resurrect local composition state.
            self.forget_transactions();
        }
    }

    fn binding(&self, epoch: Option<u64>, pid: Option<i64>) -> Option<Binding> {
        let pid = pid?;
        (self.context["available"] == true && self.context["pid"].as_i64() == Some(pid)).then_some(
            Binding {
                epoch: epoch?,
                generation: self.context["context_generation"].as_u64()?,
                pid,
            },
        )
    }

    pub fn available(&self, epoch: Option<u64>, pid: Option<i64>) -> bool {
        self.binding(epoch, pid).is_some()
    }

    pub fn busy(&self) -> bool {
        !self.queue.is_empty()
    }

    pub fn unsent_commits(&self) -> usize {
        self.queue
            .iter()
            .filter(|composition| matches!(composition.terminal, Some(Terminal::Commit(_))))
            .count()
            - usize::from(matches!(self.in_flight, Some((_, Operation::Commit))))
    }

    pub fn forget_transactions(&mut self) {
        self.queue.clear();
        self.in_flight = None;
        self.composing = false;
    }

    pub fn disconnected(&mut self) {
        self.forget_transactions();
        self.context = Value::Null;
    }

    fn current(&mut self, binding: Binding) -> Result<&mut Composition> {
        if self.queue.back().is_none_or(|last| last.terminal.is_some()) {
            ensure!(
                self.queue.len() < MAX_TRANSACTIONS,
                "IME transaction queue full; commit was not silently dropped"
            );
            self.serial = self
                .serial
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("IME composition ID exhausted"))?;
            self.queue.push_back(Composition {
                id: format!("gui-{}-{}", binding.epoch, self.serial),
                binding,
                begun: false,
                next_sequence: 1,
                update: None,
                terminal: None,
            });
        }
        let current = self.queue.back_mut().unwrap();
        ensure!(
            current.binding == binding,
            "IME binding changed before context invalidation"
        );
        Ok(current)
    }

    /// egui-winit may emit Disabled, Commit, Disabled for one Windows result.
    /// Delay Disabled until the batch ends so it never cancels that Commit.
    pub fn events(&mut self, events: &[ImeEvent], epoch: u64, pid: i64) -> Result<()> {
        let binding = self
            .binding(Some(epoch), Some(pid))
            .ok_or_else(|| anyhow::anyhow!("IME context is unavailable for this target"))?;
        let mut disabled = false;
        for event in events {
            match event {
                ImeEvent::Enabled => disabled = false,
                ImeEvent::Preedit(text) => {
                    ensure!(
                        text.encode_utf16().count() <= MAX_TEXT_UNITS,
                        "IME preedit exceeds 4096 UTF-16 units"
                    );
                    self.current(binding)?.update = Some(text.clone());
                    self.composing = true;
                    disabled = false;
                }
                ImeEvent::Commit(text) => {
                    ensure!(
                        text.encode_utf16().count() <= MAX_TEXT_UNITS,
                        "IME commit exceeds 4096 UTF-16 units"
                    );
                    // Even a commit without preedit requires its own Begin.
                    self.current(binding)?.terminal = Some(Terminal::Commit(text.clone()));
                    self.composing = false;
                    disabled = false;
                }
                ImeEvent::Disabled => disabled = true,
            }
        }
        if disabled {
            self.cancel_uncommitted();
        }
        Ok(())
    }

    fn cancel_uncommitted(&mut self) {
        self.composing = false;
        if let Some(last) = self.queue.back_mut()
            && last.terminal.is_none()
        {
            last.update = None;
            last.terminal = Some(Terminal::Cancel);
        }
    }

    /// Focus loss cancels the transaction that may have reached the service.
    /// An already sent Commit is never replayed or turned into a new request.
    pub fn cancel(&mut self) {
        self.composing = false;
        self.queue.truncate(1);
        if let Some(first) = self.queue.front_mut() {
            if matches!(
                self.in_flight,
                Some((_, Operation::Commit | Operation::Cancel))
            ) {
                return;
            }
            first.update = None;
            first.terminal = Some(Terminal::Cancel);
        }
    }

    /// The caller reserves its ordinary control request ID before sending.
    pub fn next_request(&mut self, id: u64) -> Option<Value> {
        if self.in_flight.is_some() {
            return None;
        }
        while self
            .queue
            .front()
            .is_some_and(|first| !first.begun && matches!(first.terminal, Some(Terminal::Cancel)))
        {
            self.queue.pop_front();
        }
        let first = self.queue.front_mut()?;
        let mut request = json!({
            "epoch":first.binding.epoch,
            "context_generation":first.binding.generation,
            "composition_id":first.id,
        });
        let operation = if !first.begun {
            request["op"] = json!("ime_begin");
            Operation::Begin
        } else if let Some(text) = first.update.take() {
            request["op"] = json!("ime_update");
            request["selection_start"] = json!(text.encode_utf16().count());
            request["selection_length"] = json!(0);
            request["text"] = json!(text);
            Operation::Update
        } else {
            match first.terminal.as_ref()? {
                Terminal::Commit(text) => {
                    request["op"] = json!("ime_commit");
                    request["text"] = json!(text);
                    Operation::Commit
                }
                Terminal::Cancel => {
                    request["op"] = json!("ime_cancel");
                    Operation::Cancel
                }
            }
        };
        if operation != Operation::Begin {
            request["sequence"] = json!(first.next_sequence);
        }
        self.in_flight = Some((id, operation));
        Some(request)
    }

    pub fn reply(&mut self, id: u64, reply: &Value) -> Result<()> {
        let Some((expected, operation)) = self.in_flight else {
            return Ok(());
        };
        if expected != id {
            return Ok(());
        }
        if reply["ok"] != true {
            self.forget_transactions();
            bail!("IME operation rejected; no retry: {}", reply["error"]);
        }
        self.in_flight = None;
        let first = self
            .queue
            .front_mut()
            .expect("in-flight IME operation owns a transaction");
        match operation {
            Operation::Begin | Operation::Update => {
                if operation == Operation::Begin {
                    first.begun = true;
                } else {
                    first.next_sequence += 1;
                }
                ensure!(
                    reply["result"]["next_sequence"].as_u64() == Some(first.next_sequence),
                    "IME sequence ACK mismatch; no retry"
                );
            }
            Operation::Commit | Operation::Cancel => {
                self.queue.pop_front();
            }
        }
        Ok(())
    }

    /// source_rect is the cropped JPEG's Quartz extent, already corrected by
    /// the native SCK parser. Its ratio to displayed size includes both Mac
    /// content scale and image fit; egui-winit applies Windows DPI afterwards.
    pub fn candidate_rect(&self, meta: &Value, image: Rect) -> Option<Rect> {
        const SPACE: &str = "quartz_global_points_top_left";
        if self.context["coordinate_space"] != SPACE || meta["coordinate_space"] != SPACE {
            return None;
        }
        if !matches!(
            self.context["candidate_anchor_kind"].as_str(),
            Some("composition_start" | "insertion_point")
        ) {
            return None;
        }
        let caret = rect_values(&self.context["candidate_anchor_rect"])?;
        let source = rect_values(&meta["source_rect"])?;
        if source[2] <= 0.0
            || source[3] <= 0.0
            || caret[2] < 0.0
            || caret[3] <= 0.0
            || caret[0] < source[0]
            || caret[1] < source[1]
            || caret[0] + caret[2] > source[0] + source[2]
            || caret[1] + caret[3] > source[1] + source[3]
        {
            return None;
        }
        let x =
            |value: f64| image.left() + ((value - source[0]) / source[2]) as f32 * image.width();
        let y =
            |value: f64| image.top() + ((value - source[1]) / source[3]) as f32 * image.height();
        Some(Rect::from_min_max(
            Pos2::new(x(caret[0]), y(caret[1])),
            Pos2::new(x(caret[0] + caret[2]), y(caret[1] + caret[3])),
        ))
    }
}

fn rect_values(value: &Value) -> Option<[f64; 4]> {
    let array = value.as_array()?;
    if array.len() != 4 {
        return None;
    }
    let rect = [
        array[0].as_f64()?,
        array[1].as_f64()?,
        array[2].as_f64()?,
        array[3].as_f64()?,
    ];
    rect.iter().all(|v| v.is_finite()).then_some(rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui;

    fn state() -> RemoteIme {
        let mut ime = RemoteIme::default();
        ime.observe(&json!({"context_generation":4,"available":true,"pid":12,"coordinate_space":"quartz_global_points_top_left","candidate_anchor_kind":"composition_start","candidate_anchor_rect":[150,220,1,20]}));
        ime
    }
    fn ack(ime: &mut RemoteIme, id: u64, sequence: u64) {
        ime.reply(id, &json!({"ok":true,"result":{"next_sequence":sequence}}))
            .unwrap();
    }

    #[test]
    fn focus_loss_while_begin_or_update_in_flight_cancels_after_ack() {
        let mut ime = state();
        ime.events(&[ImeEvent::Preedit("拼".into())], 8, 12)
            .unwrap();
        assert_eq!(ime.next_request(1).unwrap()["op"], "ime_begin");
        ime.cancel();
        assert!(ime.next_request(2).is_none());
        ack(&mut ime, 1, 1);
        let cancel = ime.next_request(2).unwrap();
        assert_eq!(cancel["op"], "ime_cancel");
        assert_eq!(cancel["sequence"], 1);
        ack(&mut ime, 2, 2);
        assert!(!ime.busy());

        ime.events(&[ImeEvent::Preedit("音".into())], 8, 12)
            .unwrap();
        ime.next_request(3).unwrap();
        ack(&mut ime, 3, 1);
        assert_eq!(ime.next_request(4).unwrap()["op"], "ime_update");
        ime.cancel();
        ack(&mut ime, 4, 2);
        assert_eq!(ime.next_request(5).unwrap()["sequence"], 2);
    }

    #[test]
    fn disabled_commit_disabled_and_partial_commit_preserve_order() {
        let mut ime = state();
        ime.events(
            &[
                ImeEvent::Disabled,
                ImeEvent::Commit("中".into()),
                ImeEvent::Disabled,
                ImeEvent::Enabled,
                ImeEvent::Preedit("文".into()),
            ],
            8,
            12,
        )
        .unwrap();
        let begin = ime.next_request(1).unwrap();
        ack(&mut ime, 1, 1);
        let commit = ime.next_request(2).unwrap();
        assert_eq!(commit["op"], "ime_commit");
        assert_eq!(commit["text"], "中");
        ack(&mut ime, 2, 2);
        let second = ime.next_request(3).unwrap();
        assert_eq!(second["op"], "ime_begin");
        assert_ne!(begin["composition_id"], second["composition_id"]);
        ack(&mut ime, 3, 1);
        assert_eq!(ime.next_request(4).unwrap()["text"], "文");
    }

    #[test]
    fn context_change_or_disconnect_cannot_resurrect_late_begin() {
        let mut ime = state();
        ime.events(&[ImeEvent::Preedit("旧".into())], 8, 12)
            .unwrap();
        ime.next_request(1).unwrap();
        ime.observe(&json!({"context_generation":5,"available":true,"pid":12}));
        ack(&mut ime, 1, 1);
        assert!(ime.next_request(2).is_none());
        ime.events(&[ImeEvent::Commit("新".into())], 8, 12).unwrap();
        assert_eq!(ime.next_request(2).unwrap()["context_generation"], 5);
        ime.disconnected();
        ack(&mut ime, 2, 1);
        assert!(!ime.available(Some(8), Some(12)));
    }

    #[test]
    fn updates_coalesce_but_commits_are_bounded_and_never_overwritten() {
        let mut ime = state();
        ime.events(&[ImeEvent::Preedit("a".into())], 8, 12).unwrap();
        ime.next_request(1).unwrap();
        for text in ["ab", "abc", "😀"] {
            ime.events(&[ImeEvent::Preedit(text.into())], 8, 12)
                .unwrap();
        }
        ack(&mut ime, 1, 1);
        let update = ime.next_request(2).unwrap();
        assert_eq!(update["text"], "😀");
        assert_eq!(update["selection_start"], 2);
        for _ in 0..MAX_TRANSACTIONS {
            ime.events(&[ImeEvent::Commit("字".into())], 8, 12).unwrap();
        }
        assert!(ime.events(&[ImeEvent::Commit("溢".into())], 8, 12).is_err());
        assert_eq!(ime.queue.len(), MAX_TRANSACTIONS);
        assert!(
            ime.queue
                .iter()
                .all(|c| matches!(&c.terminal, Some(Terminal::Commit(text)) if text == "字"))
        );
    }

    #[test]
    fn unknown_commit_result_is_not_replayed_and_cancel_keeps_sent_commit() {
        let mut ime = state();
        ime.events(&[ImeEvent::Commit("一次".into())], 8, 12)
            .unwrap();
        ime.next_request(1).unwrap();
        ack(&mut ime, 1, 1);
        assert_eq!(ime.next_request(2).unwrap()["op"], "ime_commit");
        ime.cancel();
        assert!(ime.next_request(3).is_none());
        assert!(
            ime.reply(2, &json!({"ok":false,"error":"unknown_result"}))
                .is_err()
        );
        assert!(ime.next_request(3).is_none());
    }

    #[test]
    fn ascii_and_enter_wait_for_remote_commit_and_next_ime_waits_for_key_receipts() {
        let mut ime = state();
        let mut input = OrderedInput::default();
        ime.events(&[ImeEvent::Commit("中".into()), ImeEvent::Disabled], 8, 12)
            .unwrap();
        assert_eq!(ime.next_request(1).unwrap()["op"], "ime_begin");
        for code in [0, 36] {
            for down in [true, false] {
                input
                    .push(DeferredInput::Key {
                        code,
                        down,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    })
                    .unwrap();
            }
        }
        input
            .push(DeferredInput::Ime(vec![ImeEvent::Preedit("文".into())]))
            .unwrap();
        input
            .push(DeferredInput::Ime(vec![
                ImeEvent::Commit("文".into()),
                ImeEvent::Disabled,
            ]))
            .unwrap();
        assert!(input.pop_ready(ime.busy(), false).is_none());
        ack(&mut ime, 1, 1);
        assert_eq!(ime.next_request(2).unwrap()["op"], "ime_commit");
        assert!(input.pop_ready(ime.busy(), false).is_none());
        ack(&mut ime, 2, 2);
        let mut delivered = Vec::new();
        while let Some(DeferredInput::Key { code, down, .. }) = input.pop_ready(ime.busy(), true) {
            delivered.push((code, down));
        }
        assert_eq!(delivered, [(0, true), (0, false), (36, true), (36, false)]);
        assert!(input.pop_ready(false, true).is_none());
        let Some(DeferredInput::Ime(events)) = input.pop_ready(false, false) else {
            panic!("IME resumes only after native key receipts");
        };
        ime.events(&events, 8, 12).unwrap();
        assert_eq!(ime.next_request(3).unwrap()["op"], "ime_begin");
        // B's Commit arrived in a later GUI pass. It must advance B while
        // B is busy, rather than wait for the terminal state it produces.
        let Some(DeferredInput::Ime(events)) = input.pop_ready(ime.busy(), false) else {
            panic!("B Commit must not deadlock behind B Preedit");
        };
        ime.events(&events, 8, 12).unwrap();
        ack(&mut ime, 3, 1);
        assert_eq!(ime.next_request(4).unwrap()["op"], "ime_update");
        ack(&mut ime, 4, 2);
        assert_eq!(ime.next_request(5).unwrap()["op"], "ime_commit");
        ack(&mut ime, 5, 3);
        assert!(!ime.busy());
        assert!(input.is_empty());
    }

    #[test]
    fn key_up_on_a_new_ime_frame_completes_shift_a_before_ime_without_losing_input() {
        let mut ime = state();
        let mut input = OrderedInput::default();
        ime.events(&[ImeEvent::Commit("中".into()), ImeEvent::Disabled], 8, 12)
            .unwrap();
        ime.next_request(1).unwrap();
        ack(&mut ime, 1, 1);
        ime.next_request(2).unwrap();
        input
            .push(DeferredInput::Key {
                code: 0,
                down: true,
                repeat: false,
                modifiers: Modifiers::SHIFT,
            })
            .unwrap();
        input
            .push(DeferredInput::Modifiers(Modifiers::SHIFT))
            .unwrap();
        // The next frame brings both a new IME composition and physical A UP.
        input
            .push(DeferredInput::Ime(vec![
                ImeEvent::Enabled,
                ImeEvent::Preedit("文".into()),
            ]))
            .unwrap();
        assert!(input.complete_queued_key(0, Modifiers::NONE).unwrap());
        ack(&mut ime, 2, 2);
        let Some(DeferredInput::Key {
            code: 0,
            down: true,
            modifiers,
            ..
        }) = input.pop_ready(ime.busy(), false)
        else {
            panic!("retain the queued A DOWN");
        };
        assert_eq!(modifiers, Modifiers::SHIFT);
        assert!(matches!(
            input.pop_ready(false, true),
            Some(DeferredInput::Modifiers(Modifiers::SHIFT))
        ));
        let Some(DeferredInput::Key {
            code: 0,
            down: false,
            modifiers,
            ..
        }) = input.pop_ready(false, true)
        else {
            panic!("A UP must complete its raw segment before IME");
        };
        assert_eq!(modifiers, Modifiers::NONE);
        assert!(input.pop_ready(false, true).is_none()); // Wait for all key receipts.
        let Some(DeferredInput::Ime(events)) = input.pop_ready(ime.busy(), false) else {
            panic!("IME follows the complete Shift+A gesture");
        };
        ime.events(&events, 8, 12).unwrap();
        assert!(input.is_empty());
        assert_eq!(ime.next_request(3).unwrap()["op"], "ime_begin");
    }

    #[test]
    fn focus_loss_clears_queued_down_up_before_late_commit_ack_and_queue_is_bounded() {
        let mut ime = state();
        let mut input = OrderedInput::default();
        ime.events(&[ImeEvent::Commit("中".into())], 8, 12).unwrap();
        ime.next_request(1).unwrap();
        ack(&mut ime, 1, 1);
        ime.next_request(2).unwrap();
        for _ in 0..32 {
            for down in [true, false] {
                input
                    .push(DeferredInput::Key {
                        code: 0,
                        down,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    })
                    .unwrap();
            }
        }
        assert!(
            input
                .push(DeferredInput::Modifiers(Modifiers::NONE))
                .is_err()
        );
        assert_eq!(input.clear(), 64); // Explicitly reported by GUI focus cleanup.
        ime.cancel();
        ack(&mut ime, 2, 2);
        assert!(input.pop_ready(ime.busy(), false).is_none());
        assert!(!ime.busy()); // No phantom key-down or transaction is revived.
    }

    #[test]
    fn remote_generation_change_rejects_old_windows_composition_until_disabled_and_new_enabled() {
        let mut gate = LocalImeGate::default();
        let mut ime = state();
        let accepted = gate.filter(&[ImeEvent::Enabled, ImeEvent::Preedit("旧".into())]);
        ime.events(&accepted, 8, 12).unwrap();
        ime.next_request(1).unwrap();
        ime.observe(&json!({"context_generation":5,"available":true,"pid":12}));
        gate.invalidate();
        assert!(!gate.output_allowed());
        assert!(
            gate.filter(&[
                ImeEvent::Preedit("旧组词".into()),
                ImeEvent::Commit("旧".into())
            ])
            .is_empty()
        );
        gate.finish_pass();
        assert!(!gate.output_allowed()); // Still require the real local end.
        assert!(
            gate.filter(&[
                ImeEvent::Disabled,
                ImeEvent::Commit("迟到".into()),
                ImeEvent::Disabled
            ])
            .is_empty()
        );
        assert!(gate.output_allowed());
        assert!(gate.input_blocked());
        assert!(
            gate.filter(&[ImeEvent::Preedit("无新开始".into())])
                .is_empty()
        );
        let accepted = gate.filter(&[
            ImeEvent::Enabled,
            ImeEvent::Commit("新".into()),
            ImeEvent::Disabled,
        ]);
        ime.events(&accepted, 9, 12).unwrap();
        let begin = ime.next_request(2).unwrap();
        assert_eq!(begin["context_generation"], 5);
        assert_eq!(begin["epoch"], 9);
        ack(&mut ime, 1, 1); // Old Begin cannot acknowledge the new one.
        assert!(ime.next_request(3).is_none());
        ack(&mut ime, 2, 1);
        assert_eq!(ime.next_request(3).unwrap()["text"], "新");
    }

    #[test]
    fn local_focus_loss_and_reclaim_need_a_new_enabled_before_commit() {
        let mut gate = LocalImeGate::default();
        gate.filter(&[ImeEvent::Enabled, ImeEvent::Preedit("组词".into())]);
        gate.invalidate(); // Ownership is revoked.
        gate.focus_lost(); // A real focus loss is another local end boundary.
        assert!(
            gate.filter(&[ImeEvent::Enabled, ImeEvent::Commit("same-pass".into())])
                .is_empty()
        );
        gate.finish_pass();
        assert!(gate.output_allowed());
        assert!(gate.filter(&[ImeEvent::Commit("stale".into())]).is_empty());
        assert!(gate.input_blocked());
        let accepted = gate.filter(&[
            ImeEvent::Enabled,
            ImeEvent::Commit("new".into()),
            ImeEvent::Disabled,
        ]);
        assert_eq!(accepted.len(), 3);
        assert!(!gate.input_blocked());
    }

    #[test]
    fn candidate_anchor_uses_cropped_source_and_rejects_unknown_or_off_image_geometry() {
        let mut ime = state();
        let image = Rect::from_min_size(Pos2::new(20.0, 40.0), egui::vec2(400.0, 300.0));
        let mut meta = json!({"source_rect":[100,200,800,600],"width":1600,"height":1200,"coordinate_space":"quartz_global_points_top_left"});
        let rect = ime.candidate_rect(&meta, image).unwrap();
        assert_eq!(rect.min, Pos2::new(45.0, 50.0));
        assert_eq!(rect.height(), 10.0);
        meta["width"] = json!(800);
        meta["height"] = json!(600);
        assert_eq!(ime.candidate_rect(&meta, image), Some(rect));
        ime.context["candidate_anchor_rect"] = json!([10, 220, 1, 20]);
        assert!(ime.candidate_rect(&meta, image).is_none());
        ime.context["candidate_anchor_rect"] = Value::Null;
        assert!(ime.candidate_rect(&meta, image).is_none());
    }
}
