//! Portable validation, native ownership and diagnostic privacy contracts.
use anyremote_text::*;

fn preedit(text: &str, cursor: u32) -> Preedit {
    let text: Vec<_> = text.encode_utf16().collect();
    Preedit {
        attributes: vec![0; text.len()],
        text,
        cursor,
    }
}

#[test]
fn utf16_bounds_and_attributes_preserve_scalar_boundaries() {
    assert!(validate_text(&vec![65; MAX_TEXT]).is_ok());
    assert_eq!(
        validate_text(&vec![65; MAX_TEXT + 1]),
        Err(Error::TextTooLong)
    );
    for text in [vec![0xd800], vec![0xdc00], vec![65, 0xd800, 66]] {
        assert_eq!(validate_text(&text), Err(Error::InvalidUtf16));
    }
    assert_eq!(validate_text(&[0]), Err(Error::EmbeddedNul));
    let mut text = preedit("a😀b", 3);
    text.validate().unwrap();
    text.cursor = 2;
    assert_eq!(text.validate(), Err(Error::InvalidBoundary));
    text.cursor = 3;
    text.attributes[2] = 1;
    assert_eq!(text.validate(), Err(Error::InvalidAttributes));
}

#[test]
fn newline_adaptation_never_accepts_unrelated_document_changes() {
    let mut text = preedit("a\r\n😀b", 5);
    text.attributes = vec![0, 1, 1, 2, 2, 3];
    let mapped = text
        .for_document("a\r😀b".encode_utf16().collect())
        .unwrap();
    assert_eq!(mapped.cursor, 4);
    assert_eq!(mapped.attributes, [0, 1, 2, 2, 3]);
    assert_eq!(mapped.for_document(text.text.clone()).unwrap(), text);
    assert_eq!(
        text.for_document("A\r😀b".encode_utf16().collect()),
        Err(Error::DocumentChanged)
    );
    assert_eq!(
        text.for_document("a\r😀".encode_utf16().collect()),
        Err(Error::DocumentChanged)
    );
    assert_eq!(
        text.for_document(text_store_newlines(&text.text))
            .unwrap()
            .cursor,
        4
    );
}

#[test]
fn protected_context_never_exposes_document_or_position() {
    let mut context = Context {
        epoch: 1,
        hwnd: 2,
        supported: true,
        surrounding: Some(Surrounding {
            text: "a😀b".encode_utf16().collect(),
            selection: [1, 2],
            composition: None,
        }),
        ..Default::default()
    };
    context.validate().unwrap();
    context.surrounding.as_mut().unwrap().selection = [2, 0];
    assert_eq!(context.validate(), Err(Error::InvalidBoundary));
    context.surrounding.as_mut().unwrap().selection = [u32::MAX, 1];
    assert_eq!(context.validate(), Err(Error::InvalidBoundary));
    context.supported = false;
    context.sensitive = true;
    assert_eq!(context.validate(), Err(Error::InvalidContext));
    context.surrounding = None;
    context.caret = Some([0, 0, 1, 1]);
    assert_eq!(context.validate(), Err(Error::InvalidContext));
    context.caret = None;
    context.composition = Some(9); // Hiding metadata must retain cleanup ownership.
    context.validate().unwrap();
}

#[test]
fn legacy_insertion_capability_never_bypasses_protected_fields() {
    let mut context = Context {
        epoch: 1,
        hwnd: 2,
        can_insert: true,
        ..Default::default()
    };
    context.validate().unwrap();
    assert!(!context.supported);
    context.read_only = true;
    assert_eq!(context.validate(), Err(Error::InvalidContext));
    context.read_only = false;
    context.sensitive = true;
    assert_eq!(context.validate(), Err(Error::InvalidContext));
    context.sensitive = false;
    context.epoch = 0;
    assert_eq!(context.validate(), Err(Error::InvalidContext));
}

#[test]
fn failed_edits_and_cleanup_keep_the_last_confirmed_ownership() {
    let mut transactions = Transactions::default();
    transactions.begin(7).unwrap();
    transactions.check(7, 1).unwrap();
    // A native edit fails: do not advance. The same sequence remains expected.
    transactions.check(7, 1).unwrap();
    assert_eq!(transactions.applied(7, 2), Err(Error::InvalidSequence));
    assert_eq!(transactions.applied(8, 1), Err(Error::StaleComposition));
    assert_eq!(transactions.active(), Some((7, 0)));
    transactions.applied(7, 1).unwrap();
    assert_eq!(transactions.check(7, 1), Err(Error::InvalidSequence));
    assert_eq!(transactions.begin(8), Err(Error::Busy));
    assert_eq!(
        transactions.end(&"x".repeat(257)),
        Err(Error::LimitExceeded)
    );
    assert_eq!(transactions.active(), Some((7, 1)));
    transactions.end("cancelled").unwrap();
    assert_eq!(transactions.terminal().unwrap().composition, 7);
    assert_eq!(transactions.begin(7), Err(Error::StaleComposition));
    transactions.begin(8).unwrap();
    assert_eq!(transactions.check(7, 2), Err(Error::StaleComposition));
    assert_eq!(transactions.active(), Some((8, 0)));
}

#[test]
fn inserts_and_compositions_share_the_duplicate_rejection_floor() {
    let mut transactions = Transactions::default();
    transactions.inserted(3).unwrap();
    assert_eq!(transactions.active(), None);
    assert_eq!(transactions.begin(3), Err(Error::StaleComposition));
    transactions.begin(4).unwrap();
    assert_eq!(transactions.inserted(5), Err(Error::Busy));
    transactions.end("committed").unwrap();
    transactions.inserted(u64::MAX).unwrap();
    assert_eq!(
        transactions.check_new(u64::MAX),
        Err(Error::StaleComposition)
    );
    assert_eq!(transactions.check_new(0), Err(Error::InvalidIdentity));
}

#[test]
fn typed_failure_and_unknown_outcome_round_trip_without_losing_ownership() {
    let context = Context {
        epoch: 3,
        composition: Some(4),
        ..Default::default()
    };
    let reply = Reply::rejected(
        Failure::new(FailureKind::OutcomeUnknown, "native deadline"),
        context,
    );
    reply.validate().unwrap();
    let encoded = serde_json::to_vec(&reply).unwrap();
    assert_eq!(serde_json::from_slice::<Reply>(&encoded).unwrap(), reply);
    let mut inconsistent = reply;
    inconsistent.accepted = true;
    assert_eq!(inconsistent.validate(), Err(Error::InvalidReply));
    Reply::default().validate().unwrap();
}

#[test]
fn diagnostics_remove_text_without_changing_the_transmitted_values() {
    let text: Vec<_> = "private phrase".encode_utf16().collect();
    for operation in [
        Operation::Insert {
            context: 1,
            transaction: 1,
            text: text.clone(),
        },
        Operation::Commit {
            composition: 1,
            serial: 1,
            text: text.clone(),
        },
        Operation::Update {
            composition: 1,
            serial: 1,
            preedit: preedit("private phrase", 0),
        },
    ] {
        operation.validate().unwrap();
        let diagnostic = operation.diagnostic().to_string();
        assert!(!diagnostic.contains("\"text\""));
        assert!(diagnostic.contains("utf16_units"));
        assert!(
            serde_json::to_string(&operation)
                .unwrap()
                .contains("\"text\"")
        );
    }
    let context = Context {
        epoch: 1,
        hwnd: 2,
        supported: true,
        surrounding: Some(Surrounding {
            text,
            selection: [0, 0],
            composition: None,
        }),
        ..Default::default()
    };
    assert!(
        !Reply::accepted(context)
            .diagnostic()
            .to_string()
            .contains("\"text\"")
    );
}
