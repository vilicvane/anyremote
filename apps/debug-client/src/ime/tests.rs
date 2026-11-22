use super::*;
use anyremote_session::{RequestId, media::ViewMapping};
use anyremote_text::{Failure, FailureKind, Reply, Terminal};

const TARGET: Target = Target {
    attachment: 10,
    keyboard_epoch: 2,
    window: 20,
};
const AUTH: Option<(u64, u64)> = Some((10, 2));

fn operation(ime: &mut Ime, id: u64) -> Operation {
    let next = ime.next(Some(TARGET), AUTH).unwrap();
    ime.sent(id, &next);
    let TextCommand::Apply { operation, .. } = next else {
        panic!("expected edit")
    };
    operation
}
fn snapshot(native: bool) -> Context {
    Context {
        epoch: 3,
        revision: 1,
        hwnd: 42,
        can_insert: true,
        supported: native,
        ..Context::default()
    }
}
fn reply(id: u64, context: Context) -> ServerEvent {
    ServerEvent::TextResult {
        request_id: RequestId::new(id).unwrap(),
        attachment: 10,
        generation: Some(9),
        outcome: Ok(Reply::accepted(context)),
        cleanup: None,
    }
}
fn open(native: bool) -> (Ime, Editor) {
    let mut ime = Ime::default();
    let open = ime.next(Some(TARGET), AUTH).unwrap();
    assert!(matches!(open, TextCommand::Open { window_id: 20 }));
    ime.sent(1, &open);
    assert!(ime.editor().is_none());
    ime.server(&reply(1, snapshot(native)));
    let editor = ime.editor().unwrap();
    (ime, editor)
}
fn preedit(text: &str) -> Edit {
    let text = text.encode_utf16().collect::<Vec<_>>();
    Edit::Update(Preedit {
        cursor: text.len() as u32,
        attributes: vec![0; text.len()],
        text,
    })
}
#[test]
fn serializes_preedit_coalescing_and_partial_commits_without_replaying_text() {
    let (mut ime, editor) = open(true);
    ime.enqueue(editor, Edit::Start);
    assert!(matches!(
        operation(&mut ime, 2),
        Operation::Begin {
            context: 3,
            composition: 1
        }
    ));
    ime.enqueue(editor, preedit("n"));
    ime.enqueue(editor, preedit("ni"));
    ime.enqueue(editor, Edit::Result(vec![0x4f60]));
    ime.enqueue(editor, preedit("h"));
    ime.enqueue(editor, Edit::End);
    assert!(ime.next(Some(TARGET), AUTH).is_none());
    ime.server(&reply(77, snapshot(true)));
    assert!(ime.next(Some(TARGET), AUTH).is_none());
    ime.server(&reply(2, snapshot(true)));
    let Operation::Update {
        composition: 1,
        serial: 1,
        preedit,
    } = operation(&mut ime, 3)
    else {
        panic!()
    };
    assert_eq!(preedit.text, vec![110, 105]);
    ime.server(&reply(3, snapshot(true)));
    assert!(
        matches!(operation(&mut ime,4),Operation::Commit{composition:1,serial:2,text} if text==[0x4f60])
    );
    ime.server(&reply(4, snapshot(true)));
    assert!(matches!(
        operation(&mut ime, 5),
        Operation::Begin { composition: 2, .. }
    ));
    ime.server(&reply(5, snapshot(true)));
    assert!(matches!(
        operation(&mut ime, 6),
        Operation::Update {
            composition: 2,
            serial: 1,
            ..
        }
    ));
    ime.server(&reply(6, snapshot(true)));
    assert!(matches!(
        operation(&mut ime, 7),
        Operation::Cancel {
            composition: 2,
            serial: 2
        }
    ));
    ime.server(&reply(7, snapshot(true)));
    assert!(ime.next(Some(TARGET), AUTH).is_none());
}
#[test]
fn legacy_edit_receives_only_the_committed_string_and_unknown_outcome_is_never_retried() {
    let (mut ime, editor) = open(false);
    ime.enqueue(editor, Edit::Start);
    ime.enqueue(editor, preedit("ni"));
    assert!(ime.next(Some(TARGET), AUTH).is_none());
    ime.enqueue(editor, Edit::Result(vec![0x4f60]));
    ime.enqueue(editor, Edit::End);
    assert!(
        matches!(operation(&mut ime,2),Operation::Insert{transaction:1,context:3,text} if text==[0x4f60])
    );
    let failure = ServerEvent::TextResult {
        request_id: RequestId::new(2).unwrap(),
        attachment: 10,
        generation: Some(9),
        outcome: Err(Failure::new(FailureKind::OutcomeUnknown, "unknown")),
        cleanup: None,
    };
    assert!(ime.rejected_write(&failure));
    ime.server(&failure);
    assert!(ime.editor().is_none());
    ime.enqueue(editor, Edit::Result(vec![0x4f60]));
    assert!(matches!(
        ime.next(Some(TARGET), AUTH),
        Some(TextCommand::Close { generation: 9 })
    ));
    ime.server(&ServerEvent::TextState {
        attachment: 10,
        generation: 9,
        cleanup: CleanupResult::Complete,
    });
    assert!(ime.next(Some(TARGET), AUTH).is_none());
}
#[test]
fn retired_editor_and_locally_queued_result_cannot_edit_a_new_context() {
    let (mut ime, editor) = open(true);
    ime.enqueue(editor, Edit::Start);
    operation(&mut ime, 2);
    let mut ctx = snapshot(true);
    ctx.terminal = Some(Terminal {
        composition: 1,
        reason: "app_ended".into(),
    });
    ctx.revision += 1;
    ime.enqueue(editor, Edit::Result(vec![65]));
    ime.server(&reply(2, ctx));
    assert_ne!(ime.editor(), Some(editor));
    ime.enqueue(editor, Edit::Result(vec![65]));
    assert!(ime.next(Some(TARGET), AUTH).is_none());
    assert!(ime.next(None, None).is_none());
    let next = Target {
        attachment: 12,
        ..TARGET
    };
    let command = ime.next(Some(next), Some((12, 2))).unwrap();
    ime.sent(3, &command);
    ime.server(&reply(3, snapshot(true))); // wrong attachment
    assert!(ime.editor().is_none());
}
#[test]
fn same_lease_surface_switch_waits_for_exact_close_and_cannot_use_old_ack() {
    let (mut ime, editor) = open(true);
    let next = Target {
        window: 21,
        ..TARGET
    };
    let close = ime.next(Some(next), AUTH).unwrap();
    assert!(matches!(close, TextCommand::Close { generation: 9 }));
    ime.sent(2, &close);
    assert!(ime.editor().is_none());
    ime.enqueue(editor, Edit::Start);
    ime.server(&ServerEvent::TextState {
        attachment: 10,
        generation: 8,
        cleanup: CleanupResult::Complete,
    });
    assert!(ime.next(Some(next), AUTH).is_none());
    ime.server(&ServerEvent::TextState {
        attachment: 10,
        generation: 9,
        cleanup: CleanupResult::Complete,
    });
    let open = ime.next(Some(next), AUTH).unwrap();
    assert!(matches!(open, TextCommand::Open { window_id: 21 }));
    ime.sent(3, &open);
    ime.server(&reply(2, snapshot(true)));
    assert!(ime.editor().is_none());
}
#[test]
fn only_matching_presentation_can_position_candidates() {
    let (mut ime, _) = open(true);
    let mut frame = crate::test_support::header(21, 2);
    let ViewMapping::Window {
        geometry, surfaces, ..
    } = &mut frame.mapping
    else {
        panic!()
    };
    geometry.capture_origin = [-200, -100];
    let source = &mut surfaces[0].geometry;
    source.capture_origin = geometry.capture_origin;
    source.window = [-200, -100, -100, 0];
    source.client = [-196, -90, -105, -3];
    let g = TextGeometry {
        position_revision: source.position_revision,
        layout_revision: source.layout_revision,
        input_revision: source.input_revision,
        client: source.client,
        window: source.window,
        dpi: 144,
    };
    let mut ctx = snapshot(true);
    ctx.caret = Some([-188, -80, -188, -56]);
    let observe = |ctx: Context| ServerEvent::TextContext {
        attachment: 10,
        generation: 9,
        window_id: 20,
        geometry: g.clone(),
        context: ctx,
    };
    ime.server(&observe(ctx.clone()));
    assert_eq!(
        ime.placement_in_image(&frame),
        Some(ImePlacement {
            caret: [12, 20, 12, 44],
            document: [4, 10, 95, 97]
        })
    );
    ctx.clipped = true;
    ime.server(&observe(ctx.clone()));
    assert_eq!(ime.placement_in_image(&frame), None);
    ctx.clipped = false;
    ime.server(&observe(ctx));
    crate::test_support::surfaces(&mut frame)[0]
        .geometry
        .position_revision += 1;
    assert_eq!(ime.placement_in_image(&frame), None);
}
