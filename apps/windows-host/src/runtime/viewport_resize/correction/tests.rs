use super::*;

fn candidate(
    scale: ResizeDpiTransition,
    before: &Sample,
    after: &Sample,
    requested: [u32; 2],
    submitted: [i32; 2],
) -> Option<()> {
    super::candidate(
        scale,
        before,
        after,
        requested,
        rect(
            before.geometry.window.left,
            before.geometry.window.top,
            submitted[0],
            submitted[1],
        ),
    )
}

fn rect(left: i32, top: i32, width: i32, height: i32) -> Rect {
    Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn id4() -> (ResizeDpiTransition, Sample, Sample) {
    let device = [7; 32];
    let old = PlacementGeometry {
        window: rect(3960, 100, 900, 720),
        client: rect(3968, 131, 884, 681),
        dpi: 96,
    };
    let before = Sample {
        geometry: PlacementGeometry { dpi: 144, ..old },
        device,
        monitor_dpi: 144,
        style: 1,
        extended_style: 0,
        menu: 0,
        owner: None,
        visible: true,
        enabled: true,
        minimized: false,
        maximized: false,
        position: 2,
        layout: 2,
        input: 539,
    };
    let after = Sample {
        geometry: PlacementGeometry {
            window: rect(3960, 100, 832, 591),
            client: rect(3971, 145, 810, 535),
            dpi: 144,
        },
        position: 3,
        layout: 4,
        input: 592,
        ..before.clone()
    };
    (
        ResizeDpiTransition {
            before: old,
            device,
            dpi: 144,
        },
        before,
        after,
    )
}

#[test]
fn id4_old_insets_account_exactly_for_first_write_and_one_correction() {
    let (scale, before, after) = id4();
    candidate(scale, &before, &after, [816, 552], [832, 591]).unwrap();
    // These are the independently observed same-HWND steady-state bounds in
    // stage-dual-oracle: 838×608 outer minus new 22×56 chrome = 816×552 client.
    assert_eq!(insets(after.geometry), Some([11, 45, 11, 11]));
    assert_eq!([838 - 22, 608 - 56], [816, 552]);
}

#[test]
fn clamped_first_outer_is_not_a_dpi_inset_retry() {
    let (scale, before, mut after) = id4();
    for axis in [0, 1] {
        let saved = after.clone();
        if axis == 0 {
            after.geometry.window.right -= 1;
            after.geometry.client.right -= 1;
        } else {
            after.geometry.window.bottom -= 1;
            after.geometry.client.bottom -= 1;
        }
        assert!(candidate(scale, &before, &after, [816, 552], [832, 591]).is_none());
        after = saved;
    }
}

#[test]
fn unchanged_chrome_or_different_prior_chrome_has_no_correction_budget() {
    let (scale, before, mut after) = id4();
    after.geometry.client = rect(3968, 131, 816, 552);
    assert!(candidate(scale, &before, &after, [816, 552], [832, 591]).is_none());
    let (_, mut before, after) = id4();
    before.geometry.client.left += 1;
    assert!(candidate(scale, &before, &after, [816, 552], [832, 591]).is_none());
}

#[test]
fn movement_state_style_menu_and_device_changes_never_grant_correction() {
    let (scale, before, after) = id4();
    let changes: [fn(&mut Sample); 10] = [
        |s| {
            s.geometry.window.left += 1;
            s.geometry.window.right += 1;
        },
        |s| s.position += 1, // observed away-and-back movement
        |s| s.maximized = true,
        |s| s.minimized = true,
        |s| s.visible = false,
        |s| s.enabled = false,
        |s| s.style ^= 2,
        |s| s.menu = 1,
        |s| s.owner = Some(1),
        |s| s.device[0] += 1,
    ];
    for change in changes {
        let mut changed = after.clone();
        change(&mut changed);
        assert!(
            candidate(scale, &before, &changed, [816, 552], [832, 591]).is_none(),
            "{changed:?}"
        );
    }
}

#[test]
fn legacy_hwnd_or_unreached_monitor_dpi_has_no_correction_budget() {
    let (scale, before, after) = id4();
    let mut legacy = before.clone();
    legacy.geometry.dpi = 96;
    assert!(candidate(scale, &legacy, &after, [816, 552], [832, 591]).is_none());
    let mut wrong = after.clone();
    wrong.monitor_dpi = 120;
    assert!(candidate(scale, &before, &wrong, [816, 552], [832, 591]).is_none());
    let mut no_transition = scale;
    no_transition.before.dpi = 144;
    assert!(candidate(no_transition, &before, &after, [816, 552], [832, 591]).is_none());
}

#[test]
fn correction_is_one_claim_cancel_and_deadline_fenced() {
    use super::super::Control;
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(1);
    let cancelled = Control::new();
    assert!(cancelled.claim());
    cancelled.cancel();
    assert!(!cancelled.claim_correction(deadline));
    let expired = Control::new();
    assert!(expired.claim());
    assert!(!expired.claim_correction(Instant::now()));
    let permitted = Control::new();
    assert!(permitted.claim());
    assert!(permitted.claim_correction(deadline));
    assert!(!permitted.claim_correction(deadline));
}

mod native;
