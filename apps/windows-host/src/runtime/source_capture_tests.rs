//! The actual Terminal trace precise-08 entered GUI_INMOVESIZE with root
//! capture before any rectangle changed. Model only that unchanged geometry
//! here, using private HWND identities; no input or native loop is synthesized.
use super::super::resize::capture_keeps_mapping;
use super::*;

type Mutation = (&'static str, fn(&mut WindowSnapshot));

#[test]
fn initial_root_capture_can_keep_geometry_without_claiming_motion() {
    samples(|original, other| {
        assert_ne!(original.hwnd, other.hwnd);
        let mut earlier = original.clone();
        let mut current = original.clone();
        earlier.input_revision += 1;
        current.input_revision += 2;
        assert!(capture_keeps_mapping(&original, &original, &current));
        assert!(capture_keeps_mapping(&original, &earlier, &current));
        let motion = Motion::Undecided
            .observe(&original, &current, true)
            .unwrap();
        assert_eq!(motion, Motion::Undecided);
        assert!(!motion.admits(&original, &earlier, &current));

        // Tracker-wide changes do not turn an otherwise current mapping into
        // a different input lifetime. Only per-root input order matters here.
        earlier.revision = 0;
        assert!(capture_keeps_mapping(&original, &earlier, &current));
        current.input_revision = original.input_revision;
        assert!(!capture_keeps_mapping(&original, &earlier, &current));
        earlier.input_revision = original.input_revision.saturating_sub(1);
        assert!(original.input_revision > 0);
        assert!(!capture_keeps_mapping(&original, &earlier, &current));
    });
}

#[test]
fn root_capture_cannot_absorb_geometry_or_revision_aba() {
    samples(|original, _| {
        let mut current = original.clone();
        current.input_revision += 1;
        let mutations: [Mutation; 6] = [
            ("outer edge", |s| s.window.right += 1),
            ("client inset", |s| s.client.top += 1),
            ("position ABA", |s| s.position_revision += 2),
            ("layout ABA", |s| s.layout_revision += 2),
            ("DPI", |s| s.dpi += 24),
            ("translation", |s| {
                s.window = shifted(s.window, [1, 1, 1, 1]);
                s.client = shifted(s.client, [1, 1, 1, 1]);
            }),
        ];
        for (name, change) in mutations {
            let mut altered = current.clone();
            change(&mut altered);
            assert!(
                !capture_keeps_mapping(&original, &original, &altered),
                "current {name}"
            );
            assert!(
                !capture_keeps_mapping(&original, &altered, &altered),
                "both {name}"
            );
            assert!(
                !capture_keeps_mapping(&original, &altered, &current),
                "earlier {name}"
            );
        }
    });
}

#[test]
fn root_capture_requires_the_original_identity_and_eligible_state() {
    samples(|original, other| {
        let mut current = original.clone();
        current.input_revision += 1;
        assert!(!capture_keeps_mapping(&original, &original, &other));
        assert!(!capture_keeps_mapping(&original, &other, &current));
        let mutations: [Mutation; 6] = [
            ("hidden", |s| s.visible = false),
            ("disabled", |s| s.enabled = false),
            ("foreground", |s| s.foreground = false),
            ("minimized", |s| s.minimized = true),
            ("maximized", |s| s.maximized = true),
            ("empty client", |s| s.client.right = s.client.left),
        ];
        let mut wrong_hwnd = current.clone();
        wrong_hwnd.hwnd = other.hwnd;
        assert!(!capture_keeps_mapping(&original, &original, &wrong_hwnd));
        let mut owned = current.clone();
        owned.owner = Some(other.hwnd);
        assert!(!capture_keeps_mapping(&original, &original, &owned));
        let mut wrong_process = current.clone();
        wrong_process.pid = other.pid.wrapping_add(1);
        assert!(!capture_keeps_mapping(&original, &original, &wrong_process));
        let mut wrong_thread = current.clone();
        wrong_thread.thread_id = other.thread_id.wrapping_add(1);
        assert!(!capture_keeps_mapping(&original, &original, &wrong_thread));
        for (name, change) in mutations {
            let mut altered = current.clone();
            change(&mut altered);
            assert!(
                !capture_keeps_mapping(&original, &original, &altered),
                "current {name}"
            );
            assert!(
                !capture_keeps_mapping(&original, &altered, &current),
                "earlier {name}"
            );
            assert!(
                !capture_keeps_mapping(&altered, &altered, &altered),
                "original {name}"
            );
        }
    });
}
