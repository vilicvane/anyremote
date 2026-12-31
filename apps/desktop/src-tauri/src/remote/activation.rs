//! Unified "User-Initiated Activation Intent" window mapping rules shared by
//! remote tray clicks/double-clicks, tray context menu selections, and mirrored
//! system notification clicks.
//!
//! Policy invariants:
//! 1. Already-mapped window activated/restored/raised -> focus & restore it.
//! 2. Unmapped independent window opened/shown/restored/foregrounded within the
//!    short intent window -> auto-map & focus it.
//! 3. Outside an active user intent -> never auto-map or steal focus on
//!    unsolicited remote background popups.

use anyremote_debug_client::EmbeddedDirectory;
use anyremote_session::{WindowInfo, WindowRole};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// Delay before falling back to an already-visible matching window when the
/// remote click produced no new/restored/newly-foreground window transition
/// (for example double-clicking WeChat's tray icon when WeChat is already open
/// and foreground on the host, just covered by a local window on the client).
/// Measured strictly AFTER the host confirms the click so toggle-to-hide/minimize
/// catalog updates can arrive before fallback is considered.
const EXISTING_FALLBACK_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PriorWindowState {
    pub visible: bool,
    pub minimized: bool,
    pub foreground: bool,
    pub was_mapped: bool,
    pub title: String,
    pub app_group_id: Option<String>,
    pub app_name: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct ActivationIntent {
    pub session: (u64, u64),
    pub preferred_app_group_id: Option<String>,
    pub preferred_app_name: Option<String>,
    pub want_context: bool,
    pub allow_existing_fallback: bool,
    pub prior: BTreeMap<u64, PriorWindowState>,
    pub created: Instant,
    pub expires: Instant,
}

#[derive(Clone, Debug)]
pub(super) struct TrackedTrayPopup {
    pub session: (u64, u64),
    pub popup_window_id: u64,
    pub preferred_app_group_id: Option<String>,
    pub preferred_app_name: Option<String>,
    pub prior: BTreeMap<u64, PriorWindowState>,
    pub expires: Instant,
}

pub(super) fn snapshot_prior_windows(
    source: &EmbeddedDirectory,
) -> BTreeMap<u64, PriorWindowState> {
    let mapped_ids: BTreeSet<u64> = source
        .attachments
        .iter()
        .filter(|a| Some(a.connection_id) == source.connection_id)
        .filter_map(|a| a.target.window_id())
        .collect();
    source
        .windows
        .iter()
        .filter(|w| w.role == WindowRole::Independent && !w.transient_popup)
        .map(|w| {
            (
                w.window_id,
                PriorWindowState {
                    visible: w.visible,
                    minimized: w.minimized,
                    foreground: w.foreground,
                    was_mapped: mapped_ids.contains(&w.window_id),
                    title: w.title.clone(),
                    app_group_id: w.app_group_id.clone(),
                    app_name: w.app_name.clone(),
                },
            )
        })
        .collect()
}

fn app_fields_match(
    intent: &ActivationIntent,
    app_group_id: Option<&str>,
    app_name: Option<&str>,
) -> bool {
    if let Some(group) = intent.preferred_app_group_id.as_deref()
        && app_group_id == Some(group)
    {
        return true;
    }
    if let Some(name) = intent
        .preferred_app_name
        .as_deref()
        .filter(|s| !s.is_empty())
        && app_name.is_some_and(|n| n.eq_ignore_ascii_case(name))
    {
        return true;
    }
    false
}

fn app_matches(intent: &ActivationIntent, win: &WindowInfo) -> bool {
    app_fields_match(intent, win.app_group_id.as_deref(), win.app_name.as_deref())
}

/// Evaluates an active user-initiated activation intent against the latest
/// remote window catalog snapshot. Returns `Some((window_id, is_transient_popup))`
/// when a window should be mapped/restored and focused locally.
pub(super) fn select_activation_target(
    intent: &ActivationIntent,
    source: &EmbeddedDirectory,
    now: Instant,
) -> Option<(u64, bool)> {
    if now >= intent.expires || source.mapped_display.is_some() {
        return None;
    }

    let mapped_ids: BTreeSet<u64> = source
        .attachments
        .iter()
        .filter(|a| a.connection_id == intent.session.1)
        .filter_map(|a| a.target.window_id())
        .collect();

    // Pass 1: strong transition (new popup, newly shown/restored window, or
    // existing background window newly promoted to foreground).
    let strong = source
        .windows
        .iter()
        .filter(|w| {
            w.role == WindowRole::Independent
                && w.visible
                && !w.minimized
                && (intent.want_context || !w.transient_popup)
        })
        .filter_map(|w| {
            let prior = intent.prior.get(&w.window_id);
            let is_context_popup = intent.want_context && w.transient_popup && prior.is_none();
            let is_newly_shown = !prior.is_some_and(|p| p.visible && !p.minimized);
            let is_newly_foreground = w.foreground && !prior.is_some_and(|p| p.foreground);
            if !(is_context_popup || is_newly_shown || is_newly_foreground) {
                return None;
            }
            let matched_app = app_matches(intent, w);
            Some((
                (
                    is_context_popup,
                    matched_app,
                    is_newly_shown,
                    w.foreground,
                    mapped_ids.contains(&w.window_id),
                    w.window_id,
                ),
                (w.window_id, w.transient_popup),
            ))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, target)| target);

    if strong.is_some() {
        return strong;
    }

    // Pass 2: if the user explicitly activated an app whose window was ALREADY
    // visible, unminimized, and foreground on the remote host (e.g. hidden
    // behind a local window on the client), bring that matching window up once
    // the brief transition window passes without a new window appearing. If no
    // window matches the sender app (for example a tray utility toast like
    // Intel DSA opening a new tab inside an already-foreground browser), fall
    // back to the foreground window whose title changed after the click.
    if intent.allow_existing_fallback
        && !intent.want_context
        && now.saturating_duration_since(intent.created) >= EXISTING_FALLBACK_DELAY
    {
        // If the remote click toggled an already-visible window of the same app
        // to hidden or minimized, honor that native toggle rather than flashing
        // or re-attaching a retiring window via existing-window fallback.
        let prior_app_window_hidden = intent.prior.iter().any(|(wid, prior)| {
            prior.visible
                && !prior.minimized
                && app_fields_match(
                    intent,
                    prior.app_group_id.as_deref(),
                    prior.app_name.as_deref(),
                )
                && !source.windows.iter().any(|w| {
                    w.window_id == *wid
                        && w.role == WindowRole::Independent
                        && !w.transient_popup
                        && w.visible
                        && !w.minimized
                })
        });
        if prior_app_window_hidden {
            return None;
        }

        if (intent.preferred_app_group_id.is_some() || intent.preferred_app_name.is_some())
            && let Some(matched) = source
                .windows
                .iter()
                .filter(|w| {
                    w.role == WindowRole::Independent
                        && !w.transient_popup
                        && w.visible
                        && !w.minimized
                        && app_matches(intent, w)
                })
                .max_by_key(|w| (mapped_ids.contains(&w.window_id), w.foreground, w.window_id))
        {
            return Some((matched.window_id, false));
        }

        return source
            .windows
            .iter()
            .filter(|w| {
                w.role == WindowRole::Independent
                    && !w.transient_popup
                    && w.visible
                    && !w.minimized
                    && w.foreground
                    && intent
                        .prior
                        .get(&w.window_id)
                        .is_some_and(|p| p.foreground && p.title != w.title)
            })
            .max_by_key(|w| (mapped_ids.contains(&w.window_id), w.window_id))
            .map(|w| (w.window_id, false));
    }

    None
}

/// Returns `true` once `EXISTING_FALLBACK_DELAY` has elapsed and a non-context
/// user activation toggled a previously visible, unmapped matching window into
/// hidden or minimized state (covering both hide-to-tray and minimize-to-taskbar
/// apps so the client can briefly pulse the Remote taskbar anchor).
pub(super) fn hid_unmapped_prior_window(
    intent: &ActivationIntent,
    source: &EmbeddedDirectory,
    now: Instant,
) -> bool {
    if intent.want_context
        || source.mapped_display.is_some()
        || now.saturating_duration_since(intent.created) < EXISTING_FALLBACK_DELAY
    {
        return false;
    }
    intent.prior.iter().any(|(wid, prior)| {
        prior.visible
            && !prior.minimized
            && !prior.was_mapped
            && app_fields_match(
                intent,
                prior.app_group_id.as_deref(),
                prior.app_name.as_deref(),
            )
            && !source.windows.iter().any(|w| {
                w.window_id == *wid
                    && w.role == WindowRole::Independent
                    && !w.transient_popup
                    && w.visible
                    && !w.minimized
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{Attachment, Geometry, ViewTarget};

    fn win(
        id: u64,
        group: Option<&str>,
        app_name: Option<&str>,
        visible: bool,
        minimized: bool,
        foreground: bool,
        transient_popup: bool,
    ) -> WindowInfo {
        WindowInfo {
            window_id: id,
            app_id: id,
            title: format!("win-{id}"),
            app_name: app_name.map(str::to_owned),
            app_group_id: group.map(str::to_owned),
            parent_window_id: None,
            role: WindowRole::Independent,
            process_id: id as u32,
            process_start_time: None,
            visible,
            enabled: true,
            minimized,
            foreground,
            transient_popup,
            popup_anchor_remote: None,
            floating_overlay: false,
            no_activate: false,
            fullscreen: false,
            dpi: 96,
            monitor_dpi: 96,
            frame: None,
            mode: None,
            geometry: Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [0, 0, 400, 300],
                client: [0, 0, 400, 300],
                capture_origin: [0, 0],
            },
        }
    }

    fn dir(windows: Vec<WindowInfo>, mapped: &[u64]) -> EmbeddedDirectory {
        let mut base = super::super::tests::source();
        base.session_id = Some(1);
        base.connection_id = Some(10);
        base.remote_allowed = true;
        base.windows = windows;
        base.attachments = mapped
            .iter()
            .map(|&wid| Attachment {
                id: wid,
                connection_id: 10,
                target: ViewTarget::Window {
                    app_id: wid,
                    window_id: wid,
                },
            })
            .collect();
        base
    }

    #[test]
    fn tray_double_click_maps_restored_newly_foreground_and_already_foreground_windows() {
        let now = Instant::now();

        // 1. Minimized unmapped window restored to visible -> auto-mapped.
        let before = dir(
            vec![win(
                100,
                Some("grp-wx"),
                Some("WeChat"),
                true,
                true,
                false,
                false,
            )],
            &[],
        );
        let intent = ActivationIntent {
            session: (1, 10),
            preferred_app_group_id: Some("grp-wx".into()),
            preferred_app_name: Some("WeChat".into()),
            want_context: false,
            allow_existing_fallback: true,
            prior: snapshot_prior_windows(&before),
            created: now,
            expires: now + Duration::from_secs(2),
        };
        let after_restore = dir(
            vec![win(
                100,
                Some("grp-wx"),
                Some("WeChat"),
                true,
                false,
                true,
                false,
            )],
            &[],
        );
        assert_eq!(
            select_activation_target(&intent, &after_restore, now),
            Some((100, false))
        );

        // 2. Background visible unmapped window brought to foreground -> auto-mapped.
        let before_bg = dir(
            vec![
                win(
                    100,
                    Some("grp-wx"),
                    Some("WeChat"),
                    true,
                    false,
                    false,
                    false,
                ),
                win(
                    200,
                    Some("grp-term"),
                    Some("Terminal"),
                    true,
                    false,
                    true,
                    false,
                ),
            ],
            &[200],
        );
        let intent_bg = ActivationIntent {
            prior: snapshot_prior_windows(&before_bg),
            ..intent.clone()
        };
        let after_fg = dir(
            vec![
                win(
                    100,
                    Some("grp-wx"),
                    Some("WeChat"),
                    true,
                    false,
                    true,
                    false,
                ),
                win(
                    200,
                    Some("grp-term"),
                    Some("Terminal"),
                    true,
                    false,
                    false,
                    false,
                ),
            ],
            &[200],
        );
        assert_eq!(
            select_activation_target(&intent_bg, &after_fg, now),
            Some((100, false))
        );

        // 3. Already mapped & already foreground on host (covered locally) -> fallback after 250ms.
        let already_fg = dir(
            vec![win(
                100,
                Some("grp-wx"),
                Some("WeChat"),
                true,
                false,
                true,
                false,
            )],
            &[100],
        );
        let intent_existing = ActivationIntent {
            prior: snapshot_prior_windows(&already_fg),
            ..intent.clone()
        };
        assert_eq!(
            select_activation_target(&intent_existing, &already_fg, now),
            None
        );
        assert_eq!(
            select_activation_target(
                &intent_existing,
                &already_fg,
                now + Duration::from_millis(200),
            ),
            None
        );
        assert_eq!(
            select_activation_target(
                &intent_existing,
                &already_fg,
                now + Duration::from_millis(260),
            ),
            Some((100, false))
        );

        // 4. Context click prefers newly appeared transient popup over background windows.
        let intent_ctx = ActivationIntent {
            want_context: true,
            allow_existing_fallback: false,
            prior: snapshot_prior_windows(&before_bg),
            ..intent.clone()
        };
        let with_menu = dir(
            vec![
                win(
                    100,
                    Some("grp-wx"),
                    Some("WeChat"),
                    true,
                    false,
                    false,
                    false,
                ),
                win(300, Some("grp-wx"), Some("WeChat"), true, false, true, true),
            ],
            &[],
        );
        assert_eq!(
            select_activation_target(&intent_ctx, &with_menu, now),
            Some((300, true))
        );

        // 5. Cross-app toast (e.g. Intel DSA tray utility) opening a new tab
        //    inside an already-foreground browser changes that foreground
        //    window's title -> fallback selects it after EXISTING_FALLBACK_DELAY.
        let browser_before = dir(
            vec![win(
                400,
                Some("grp-chrome"),
                Some("Google Chrome"),
                true,
                false,
                true,
                false,
            )],
            &[400],
        );
        let cross_app_intent = ActivationIntent {
            session: (1, 10),
            preferred_app_group_id: Some("grp-intel-dsa".into()),
            preferred_app_name: Some("Intel Driver & Support Assistant".into()),
            want_context: false,
            allow_existing_fallback: true,
            prior: snapshot_prior_windows(&browser_before),
            created: now,
            expires: now + Duration::from_secs(2),
        };
        assert_eq!(
            select_activation_target(
                &cross_app_intent,
                &browser_before,
                now + Duration::from_millis(260),
            ),
            None
        );
        let mut browser_after = browser_before.clone();
        browser_after.windows[0].title = "Intel Driver & Support Assistant - Google Chrome".into();
        assert_eq!(
            select_activation_target(
                &cross_app_intent,
                &browser_after,
                now + Duration::from_millis(260),
            ),
            Some((400, false))
        );

        // 6. Expired intent or desktop mode never auto-maps.
        assert_eq!(
            select_activation_target(&intent, &after_restore, now + Duration::from_secs(3)),
            None
        );
        let mut desktop = after_restore.clone();
        desktop.mapped_display = Some(1);
        assert_eq!(select_activation_target(&intent, &desktop, now), None);
    }

    #[test]
    fn tray_toggle_hide_or_minimize_suppresses_existing_window_fallback() {
        let now = Instant::now();
        let before = dir(
            vec![
                win(
                    500,
                    Some("grp-player"),
                    Some("MusicPlayer"),
                    true,
                    false,
                    false,
                    false,
                ),
                win(
                    501,
                    Some("grp-player"),
                    Some("MusicPlayer"),
                    true,
                    false,
                    false,
                    false,
                ),
            ],
            &[],
        );
        let intent = ActivationIntent {
            session: (1, 10),
            preferred_app_group_id: Some("grp-player".into()),
            preferred_app_name: Some("MusicPlayer".into()),
            want_context: false,
            allow_existing_fallback: true,
            prior: snapshot_prior_windows(&before),
            created: now,
            expires: now + Duration::from_secs(2),
        };

        // Main window minimized by the native tray toggle -> do not flash-map
        // either the minimized window or a secondary window of the same app.
        let after_minimize = dir(
            vec![
                win(
                    500,
                    Some("grp-player"),
                    Some("MusicPlayer"),
                    true,
                    true,
                    false,
                    false,
                ),
                win(
                    501,
                    Some("grp-player"),
                    Some("MusicPlayer"),
                    true,
                    false,
                    false,
                    false,
                ),
            ],
            &[],
        );
        assert_eq!(
            select_activation_target(&intent, &after_minimize, now + Duration::from_millis(300)),
            None
        );
        assert!(
            !hid_unmapped_prior_window(&intent, &after_minimize, now + Duration::from_millis(100)),
            "must wait out the fallback grace before reporting toggle-hide"
        );
        assert!(hid_unmapped_prior_window(
            &intent,
            &after_minimize,
            now + Duration::from_millis(300)
        ));

        // Main window hidden/retired to tray by the native tray toggle -> suppressed.
        let after_hide = dir(
            vec![win(
                501,
                Some("grp-player"),
                Some("MusicPlayer"),
                true,
                false,
                false,
                false,
            )],
            &[],
        );
        assert_eq!(
            select_activation_target(&intent, &after_hide, now + Duration::from_millis(300)),
            None
        );
        assert!(hid_unmapped_prior_window(
            &intent,
            &after_hide,
            now + Duration::from_millis(300)
        ));

        // Already-mapped window minimized via tray toggle should NOT trigger
        // the unmapped-preview anchor pulse.
        let before_mapped = dir(
            vec![win(
                500,
                Some("grp-player"),
                Some("MusicPlayer"),
                true,
                false,
                true,
                false,
            )],
            &[500],
        );
        let intent_mapped = ActivationIntent {
            prior: snapshot_prior_windows(&before_mapped),
            ..intent.clone()
        };
        assert!(!hid_unmapped_prior_window(
            &intent_mapped,
            &after_minimize,
            now + Duration::from_millis(300)
        ));

        // Closing an unrelated app's window must NOT suppress fallback for the clicked app.
        let before_with_other = dir(
            vec![
                win(
                    500,
                    Some("grp-player"),
                    Some("MusicPlayer"),
                    true,
                    false,
                    true,
                    false,
                ),
                win(
                    600,
                    Some("grp-other"),
                    Some("OtherApp"),
                    true,
                    false,
                    false,
                    false,
                ),
            ],
            &[500],
        );
        let intent_with_other = ActivationIntent {
            prior: snapshot_prior_windows(&before_with_other),
            ..intent
        };
        let after_other_closed = dir(
            vec![win(
                500,
                Some("grp-player"),
                Some("MusicPlayer"),
                true,
                false,
                true,
                false,
            )],
            &[500],
        );
        assert_eq!(
            select_activation_target(
                &intent_with_other,
                &after_other_closed,
                now + Duration::from_millis(300),
            ),
            Some((500, false))
        );
    }
}
