use super::*;

fn scale(dpi: u32, revision: u64) -> Scale {
    Scale { dpi, revision }
}

fn confirm_request(state: &mut Restoration, original: u32, dpi: u32, revision: u64) {
    let sequence = state.requested(dpi).unwrap();
    state.accepted(sequence);
    state.confirm(original, scale(dpi, revision)).unwrap();
}

fn restore(state: &mut Restoration, original: u32, current: Scale) -> u64 {
    let RestoreAction::Submit(sequence) = state.restore(scale(original, 0), current).unwrap()
    else {
        panic!("expected one countermand");
    };
    sequence
}

fn request(leases: &Reservations, count: usize, observed: &[u32]) -> Option<[u32; MAX_PATHS + 2]> {
    topology_request(count, 144, observed.iter().copied(), &leases.restorations).unwrap()
}

#[test]
fn growth_cannot_overwrite_a_parked_restoration_with_stale_readback() {
    let mut leases = Reservations::default();
    for connector in 0..3 {
        leases.reserve(connector).unwrap();
    }
    confirm_request(&mut leases.restorations[0], 96, 144, 2);
    confirm_request(&mut leases.restorations[1], 144, 192, 3);
    // Confirmed adapted paths can coexist with a new path. Dirty alone is not
    // a topology barrier; only an outstanding, unconfirmed native intent is.
    assert_eq!(
        request(&leases, 3, &[144, 192]),
        Some([1, 3, 150, 200, 150, 0])
    );

    // B is logically detached while A and pre-attached C remain available.
    // The driver accepted B's 144 DPI countermand, but Windows still reports
    // 192. Sending [150, 200, 150] here would erase the accepted countermand.
    let sequence = restore(&mut leases.restorations[1], 144, scale(192, 3));
    leases.restorations[1].accepted(sequence);
    assert_eq!(request(&leases, 3, &[144, 192]), None);
    assert_eq!(request(&leases, 1, &[144, 192]), None);
    assert!(leases.release(1).is_err());
    assert!(leases.holders[1]);

    // Existing paths retain their own per-path operations during this wait.
    confirm_request(&mut leases.restorations[0], 96, 168, 4);
    assert_eq!(
        leases.restorations[1]
            .restore(scale(144, 0), scale(192, 4))
            .unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(request(&leases, 3, &[168, 192]), None);
    assert_eq!(
        leases.restorations[1]
            .restore(scale(144, 0), scale(144, 5))
            .unwrap(),
        RestoreAction::Complete
    );
    leases.release(1).unwrap();
    assert_eq!(leases.holders, [true, false, true, false]);
    assert_eq!(
        request(&leases, 3, &[168, 144]),
        Some([1, 3, 175, 150, 150, 0])
    );
}

#[test]
fn uncertain_or_os_adjusted_write_keeps_topology_fenced_until_its_countermand_is_proven() {
    let mut leases = Reservations::default();
    leases.reserve(0).unwrap();
    let original_request = leases.restorations[0].requested(144).unwrap();
    assert_eq!(request(&leases, 2, &[96]), None);
    // Neither a known different effective DPI nor a failed normal confirmation
    // means the original request was harmless. Only cleanup may supersede it.
    leases.restorations[0].accepted(original_request);
    assert!(leases.restorations[0].confirm(96, scale(120, 2)).is_err());
    assert!(leases.restorations[0].requested(96).is_err());
    let countermand = restore(&mut leases.restorations[0], 96, scale(120, 2));
    leases.restorations[0].accepted(original_request);
    assert_eq!(
        leases.restorations[0]
            .restore(scale(96, 0), scale(96, 3))
            .unwrap(),
        RestoreAction::Pending
    );
    assert!(leases.release(0).is_err());
    assert!(leases.reserve(0).is_err());
    assert_eq!(request(&leases, 2, &[96]), None);
    leases.restorations[0].accepted(countermand);
    assert_eq!(
        leases.restorations[0]
            .restore(scale(96, 0), scale(120, 4))
            .unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(request(&leases, 2, &[120]), None);
    assert_eq!(
        leases.restorations[0]
            .restore(scale(96, 0), scale(96, 5))
            .unwrap(),
        RestoreAction::Complete
    );
    assert_eq!(request(&leases, 2, &[96]), Some([1, 2, 100, 150, 0, 0]));
}

#[test]
fn all_owner_cleanup_then_connector_reuse_has_no_leftover_hint_or_renumbering() {
    let mut leases = Reservations::default();
    for connector in 0..MAX_PATHS {
        leases.reserve(connector).unwrap();
        confirm_request(&mut leases.restorations[connector], 96, 144, 2);
        assert!(leases.release(connector).is_err());
        let sequence = restore(&mut leases.restorations[connector], 96, scale(144, 2));
        leases.restorations[connector].accepted(sequence);
    }
    // Out-of-order shutdown cannot shrink the topology ahead of another owner.
    for connector in [2, 0, 3, 1] {
        assert_eq!(request(&leases, 1, &[96, 96, 96, 96]), None);
        assert_eq!(
            leases.restorations[connector]
                .restore(scale(96, 0), scale(96, 3))
                .unwrap(),
            RestoreAction::Complete
        );
        leases.release(connector).unwrap();
    }
    assert_eq!(leases.holders, [false; MAX_PATHS]);
    assert_eq!(
        request(&leases, 1, &[96, 96, 96, 96]),
        Some([1, 1, 100, 0, 0, 0])
    );
    let connector = free_connector(1, 2, &leases.holders).unwrap().unwrap();
    assert_eq!(connector, 1);
    leases.reserve(connector).unwrap();
    assert_eq!(leases.restorations[connector].sequence, 0);
    // A new owner's already-matching original DPI needs no native no-op write
    // or new revision, and never inherits the retired owner's old hint.
    leases.restorations[connector]
        .confirm(120, scale(120, 3))
        .unwrap();
    assert_eq!(
        leases.restorations[connector]
            .restore(scale(120, 0), scale(120, 3))
            .unwrap(),
        RestoreAction::Complete
    );
    leases.release(connector).unwrap();
    assert_eq!(
        request(&leases, 2, &[96, 120]),
        Some([1, 2, 100, 125, 0, 0])
    );
}
