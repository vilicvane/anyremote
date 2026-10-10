use anyremote_thumbbar_probe::model::{Button, Toolbar};

fn initial() -> Toolbar {
    let mut toolbar = Toolbar::from_first_publication();
    toolbar.add(
        [701, 11, 4093]
            .into_iter()
            .map(|id| Button {
                id,
                mask: 12,
                flags: Some(0),
                tip: Some("original".encode_utf16().collect()),
                ..Default::default()
            })
            .collect(),
        true,
    );
    toolbar
}

#[test]
fn partial_unordered_update_preserves_membership_order_and_unmasked_fields() {
    let mut toolbar = initial();
    toolbar.update(
        vec![
            Button {
                id: 4093,
                mask: 8,
                flags: Some(1),
                ..Default::default()
            },
            Button {
                id: 701,
                mask: 4,
                flags: Some(1),
                tip: Some("new".encode_utf16().collect()),
                ..Default::default()
            },
        ],
        true,
    );
    assert_eq!(
        toolbar.buttons.iter().map(|b| b.id).collect::<Vec<_>>(),
        [701, 11, 4093]
    );
    assert_eq!(toolbar.click_word(701).unwrap(), 0x180002bd);
    assert!(toolbar.click_word(4093).is_err());
    assert_eq!(
        toolbar.buttons[2].tip,
        Some("original".encode_utf16().collect())
    );
}

#[test]
fn late_partial_updates_and_failed_replays_never_claim_complete_state() {
    let mut toolbar = Toolbar::default();
    toolbar.update(initial().buttons, true);
    toolbar.add(initial().buttons, false);
    assert!(!toolbar.complete);
    assert!(toolbar.click_word(701).is_err());
    toolbar.add(initial().buttons, true);
    assert!(
        !toolbar.complete,
        "even a successful late replay is not authoritative"
    );
    assert!(toolbar.click_word(701).is_err());
}

#[test]
fn repeated_add_does_not_reset_existing_toolbar_state() {
    let mut toolbar = initial();
    toolbar.update(
        vec![Button {
            id: 701,
            mask: 8,
            flags: Some(1),
            ..Default::default()
        }],
        true,
    );
    toolbar.add(initial().buttons, true);
    assert_eq!(toolbar.buttons[0].flags, Some(1));
    assert!(toolbar.click_word(701).is_err());
}

#[test]
fn failed_updates_and_unrepresentable_or_inactive_clicks_are_rejected() {
    let mut toolbar = initial();
    toolbar.update(
        vec![Button {
            id: 701,
            mask: 8,
            flags: Some(1),
            ..Default::default()
        }],
        false,
    );
    assert!(toolbar.click_word(701).is_ok());
    for flags in [1, 8, 16] {
        toolbar.buttons[0].flags = Some(flags);
        assert!(toolbar.click_word(701).is_err());
    }
    toolbar.buttons[0].id = 0x10000;
    toolbar.buttons[0].flags = Some(0);
    assert!(toolbar.click_word(0x10000).is_err());
}
