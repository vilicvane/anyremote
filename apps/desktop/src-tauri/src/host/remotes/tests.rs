use super::*;
use crate::remote::tests::snapshot;

fn config(id: &str, port: u16) -> RemoteConfig {
    RemoteConfig::profile(
        id.into(),
        format!("Host {id}"),
        ([127, 0, 0, 1], port).into(),
        format!("{id}.json").into(),
    )
}

fn session(config: &RemoteConfig, attempt: Attempt) -> RemoteSession {
    RemoteSession::new(config.clone(), attempt, None, |_| {}, |_, _| {}, |_| {})
}

fn register(remotes: &mut Remotes, config: &RemoteConfig) -> Attempt {
    assert!(remotes.install(config.clone()).unwrap());
    let attempt = remotes.allocate().unwrap();
    let entry = remotes.entry_mut(&config.backend_id).unwrap();
    entry.session = Some(session(config, attempt));
    entry.directory = config.initial_directory();
    attempt
}

fn tokens(directory: &Directory) -> Vec<&str> {
    let backend = &directory.backends[0];
    let app = &directory.applications[0].id;
    let window = &directory.windows[0].id;
    assert_eq!(*app, directory.windows[0].application_id);
    assert_eq!(*window, directory.mappings[0].window_id);
    assert_eq!(*window, backend.exchange.as_ref().unwrap().target_id);
    assert_eq!(*window, backend.microphone.as_ref().unwrap().target_id);
    vec![
        app,
        window,
        &directory.displays[0].id,
        &backend.commands.launchers[0].token,
        &backend.commands.close_apps[app],
        backend.commands.return_control.as_deref().unwrap(),
        &backend.exchange.as_ref().unwrap().token,
        &backend.microphone.as_ref().unwrap().token,
    ]
}

#[test]
fn simultaneous_identical_wire_ids_stay_separate_across_updates_offline_and_readd() {
    let mut remotes = Remotes::default();
    let a = config("first", 4001);
    let b = config("second", 4002);
    let first = register(&mut remotes, &a);
    let second = register(&mut remotes, &b);
    let da = snapshot(&a, first);
    let db = snapshot(&b, second);
    assert!(remotes.observe("second", second, db.clone()).changed);
    assert!(remotes.observe("first", first, da.clone()).changed);
    assert!(!remotes.observe("first", first, da.clone()).changed);
    assert_eq!(
        remotes.aggregate().windows,
        [da.windows[0].clone(), db.windows[0].clone()]
    );
    for (left, right) in tokens(&da).into_iter().zip(tokens(&db)) {
        let (a, a_local) = remotes.route(left).unwrap();
        let (b, b_local) = remotes.route(right).unwrap();
        assert_ne!(left, right);
        if a_local.starts_with("launch-") {
            assert_eq!(a_local, "launch-11-21-Draw_A.v3");
        } else {
            assert!(
                left.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            );
        }
        assert_eq!((a.attempt(), b.attempt()), (first, second));
        assert_eq!(a_local, b_local);
    }
    assert!(
        remotes
            .observe("first", first, a.directory("offline", "失去连接"))
            .changed
    );
    assert!(!remotes.observe("first", first, da.clone()).changed);
    assert_eq!(remotes.aggregate().windows, db.windows);
    assert!(tokens(&da).into_iter().all(|id| remotes.route(id).is_err()));
    assert!(tokens(&db).into_iter().all(|id| remotes.route(id).is_ok()));

    remotes.disconnect("first", true).unwrap();
    let replacement = register(&mut remotes, &a);
    assert_ne!(first, replacement);
    assert!(!remotes.observe("first", first, da.clone()).changed);
    assert!(
        remotes
            .observe("first", replacement, snapshot(&a, replacement))
            .changed
    );
    assert!(tokens(&da).into_iter().all(|id| remotes.route(id).is_err()));
    assert!(tokens(&db).into_iter().all(|id| remotes.route(id).is_ok()));
}

#[test]
fn saving_same_address_keeps_live_environment_connection_and_guards_endpoint_edits() {
    let mut remotes = Remotes::default();
    let mut temporary = config("env", 4001);
    temporary.temporary = true;
    let generation = register(&mut remotes, &temporary);
    let a = config("saved", 4001);
    assert!(remotes.install(a.clone()).unwrap());
    assert!(remotes.check_start("saved").is_err());
    assert!(remotes.check_start("env").unwrap().is_none());
    assert!(
        remotes
            .observe("env", generation, snapshot(&temporary, generation))
            .changed
    );
    assert!(remotes.install(config("other", 4002)).unwrap());
    assert!(remotes.check_start("other").unwrap().is_some());
    assert!(remotes.check(&config("env", 4003)).is_err());
    // Renames of a live saved profile also survive subsequent publications.
    let generation_b = register(&mut remotes, &config("other", 4002));
    let mut changed = config("other", 4002);
    changed.name = "New name".into();
    remotes.install(changed.clone()).unwrap();
    remotes.observe(
        "other",
        generation_b,
        snapshot(&config("other", 4002), generation_b),
    );
    assert_eq!(
        remotes.entry("other").unwrap().directory.backends[0].name,
        "New name"
    );
    remotes.disconnect("env", false).unwrap();
    assert!(remotes.check_start("saved").unwrap().is_some());
    remotes.install(a).unwrap();
    assert!(remotes.entry("env").is_err());
    assert!(!remotes.install(temporary).unwrap());
}

#[test]
fn only_last_queued_start_survives_rapid_change_at_one_endpoint() {
    let c = config("host", 4001);
    let (_, stopped) = oneshot::channel();
    let worker = Worker {
        pending: Arc::new(Mutex::new(Some(Transition::default()))),
        stopped,
    };
    for n in 1..=16 {
        assert!(worker.replace(&mut Transition {
            retired: None,
            next: Some(session(&c, Attempt(n)))
        }));
    }
    let work = worker.pending.lock().unwrap().take().unwrap();
    assert_eq!(work.next.unwrap().attempt(), Attempt(16));
    let mut later = Transition {
        retired: None,
        next: Some(session(&c, Attempt(17))),
    };
    assert!(!worker.replace(&mut later));
    assert_eq!(later.next.unwrap().attempt(), Attempt(17));
}

#[test]
fn desired_online_schedules_bounded_backoff_and_halts_on_revocation_or_manual_disconnect() {
    let mut remotes = Remotes::default();
    let a = config("first", 4001);
    let mut attempt = register(&mut remotes, &a);
    remotes.set_desired_online("first", true).unwrap();

    for expected_ms in [1_000, 2_000, 4_000, 8_000, 15_000, 15_000] {
        let outcome = remotes.observe("first", attempt, a.directory("offline", "连接中断"));
        assert!(outcome.changed);
        let (generation, delay) = outcome.reconnect.expect("backoff scheduled");
        assert_eq!(delay, Duration::from_millis(expected_ms));
        assert!(remotes.should_reconnect("first", generation));
        attempt = remotes.allocate().unwrap();
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt));
        entry.directory = a.initial_directory();
        assert!(!remotes.should_reconnect("first", generation));
    }

    // Online snapshot resets failure count back to initial 1s backoff.
    assert!(
        remotes
            .observe("first", attempt, snapshot(&a, attempt))
            .changed
    );
    let outcome = remotes.observe("first", attempt, a.directory("offline", "服务重启"));
    let (generation, delay) = outcome.reconnect.expect("reset backoff");
    assert_eq!(delay, Duration::from_millis(1_000));
    assert!(remotes.should_reconnect("first", generation));

    // Launcher activation wakes due reconnects immediately and invalidates the pending timer generation.
    assert_eq!(
        remotes.take_immediate_reconnects(),
        vec!["first".to_owned()]
    );
    assert!(!remotes.should_reconnect("first", generation));

    // Permanent authorization revocation disables auto-reconnect.
    attempt = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt));
        entry.directory = a.initial_directory();
    }
    let revoked = remotes.observe(
        "first",
        attempt,
        a.directory(
            "offline",
            "Windows Remote 连接已断开：client authorization revoked (code 3)",
        ),
    );
    assert!(revoked.changed);
    assert!(revoked.reconnect.is_none());
    assert!(remotes.take_immediate_reconnects().is_empty());

    // Manual disconnect also clears desired_online and cancels pending timers.
    remotes.set_desired_online("first", true).unwrap();
    attempt = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt));
        entry.directory = a.initial_directory();
    }
    let dropped = remotes.observe("first", attempt, a.directory("offline", "网络闪断"));
    let (gen_before_disconnect, _) = dropped.reconnect.unwrap();
    remotes.disconnect("first", false).unwrap();
    assert!(!remotes.should_reconnect("first", gen_before_disconnect));
}

#[test]
fn disconnect_all_retires_active_and_reconnecting_remotes_and_leaves_idle_ones_alone() {
    let mut remotes = Remotes::default();
    let a = config("first", 4001);
    let b = config("second", 4002);
    let c = config("idle", 4003);
    let attempt_a = register(&mut remotes, &a);
    let attempt_b = register(&mut remotes, &b);
    remotes.install(c.clone()).unwrap();

    remotes.set_desired_online("first", true).unwrap();
    remotes.set_desired_online("second", true).unwrap();
    assert!(
        remotes
            .observe("first", attempt_a, snapshot(&a, attempt_a))
            .changed
    );
    let dropped_b = remotes.observe("second", attempt_b, b.directory("offline", "网络闪断"));
    let (gen_b, _) = dropped_b.reconnect.unwrap();

    assert_eq!(remotes.disconnect_all(), 2);
    assert!(!remotes.should_reconnect("second", gen_b));
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].status,
        "offline"
    );
    assert_eq!(
        remotes.entry("second").unwrap().directory.backends[0].status,
        "offline"
    );
    assert_eq!(remotes.disconnect_all(), 0);
}

#[test]
fn returning_control_to_local_halts_auto_reconnect_and_allows_manual_reconnect_later() {
    let mut remotes = Remotes::default();
    let a = config("first", 4001);
    let mut attempt = register(&mut remotes, &a);
    remotes.set_desired_online("first", true).unwrap();
    assert!(
        remotes
            .observe("first", attempt, snapshot(&a, attempt))
            .changed
    );

    // Path 1: Explicit return_control command marks local return before disconnect arrives.
    remotes.mark_local_return("first");
    let offline = remotes.observe(
        "first",
        attempt,
        a.directory("offline", "Windows Remote 连接已断开：connection lost"),
    );
    assert!(offline.changed);
    assert!(offline.reconnect.is_none());
    assert!(remotes.take_immediate_reconnects().is_empty());
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].description,
        "已将会话控制权交还给远端电脑。"
    );

    // Path 2: Remote-side local takeover (restricted -> offline) also stops auto-reconnect.
    remotes.set_desired_online("first", true).unwrap();
    attempt = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt));
        entry.directory = a.initial_directory();
    }
    assert!(
        remotes
            .observe("first", attempt, snapshot(&a, attempt))
            .changed
    );
    let restricted = remotes.observe(
        "first",
        attempt,
        a.directory("restricted", "远端电脑正在本地使用此会话。"),
    );
    assert!(restricted.changed);
    assert!(restricted.reconnect.is_none());
    let offline_after_takeover = remotes.observe(
        "first",
        attempt,
        a.directory("offline", "Windows Remote 连接已断开：peer closed"),
    );
    assert!(offline_after_takeover.changed);
    assert!(offline_after_takeover.reconnect.is_none());
    assert!(remotes.take_immediate_reconnects().is_empty());
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].description,
        "已将会话控制权交还给远端电脑。"
    );

    // Subsequent manual reconnect re-enables online intent cleanly.
    remotes.set_desired_online("first", true).unwrap();
    assert_eq!(
        remotes.take_immediate_reconnects(),
        vec!["first".to_owned()]
    );
}

#[test]
fn host_local_takeover_return_and_operator_disconnect_close_reasons_halt_auto_reconnect() {
    let cases = [
        (
            "Windows Remote 连接已断开：application closed: local session active (code 0)",
            "远端电脑正在本地使用此会话。",
        ),
        (
            "Windows Remote 连接已断开：application closed: control returned to host (code 0)",
            "已将会话控制权交还给远端电脑。",
        ),
        (
            "Windows Remote 连接已断开：application closed: disconnected by local operator (code 0)",
            "远端电脑已主动断开连接。",
        ),
    ];

    for (raw_reason, expected_description) in cases {
        let mut remotes = Remotes::default();
        let a = config("first", 4001);
        let attempt = register(&mut remotes, &a);
        remotes.set_desired_online("first", true).unwrap();
        assert!(
            remotes
                .observe("first", attempt, snapshot(&a, attempt))
                .changed
        );

        let outcome = remotes.observe("first", attempt, a.directory("offline", raw_reason));
        assert!(outcome.changed);
        assert!(
            outcome.reconnect.is_none(),
            "must not schedule reconnect for {raw_reason}"
        );
        assert!(remotes.take_immediate_reconnects().is_empty());
        assert_eq!(
            remotes.entry("first").unwrap().directory.backends[0].description,
            expected_description
        );

        // User can explicitly reconnect again later.
        remotes.set_desired_online("first", true).unwrap();
        assert_eq!(
            remotes.take_immediate_reconnects(),
            vec!["first".to_owned()]
        );
    }
}

#[test]
fn exclusive_wakeup_keeps_connecting_status_polls_fast_and_respects_cancel_and_timeout() {
    let mut remotes = Remotes::default();
    let a = config("first", 4001);
    let attempt1 = register(&mut remotes, &a);
    remotes.set_desired_online("first", true).unwrap();

    let t0 = Instant::now();
    // Standby gate accepts mTLS and closes with "waking exclusive session".
    // Status must stay "connecting" (never flash "offline") and poll at 600ms.
    let wake = remotes.observe_at(
        "first",
        attempt1,
        a.directory(
            "offline",
            "Windows Remote 连接已断开：application closed: waking exclusive session (code 0)",
        ),
        t0,
    );
    assert!(wake.changed);
    let (gen1, delay1) = wake.reconnect.expect("wakeup poll scheduled");
    assert_eq!(delay1, EXCLUSIVE_WAKEUP_POLL_DELAY);
    assert!(remotes.should_reconnect("first", gen1));
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].status,
        "connecting"
    );
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].description,
        "正在唤醒远端独占会话…"
    );
    // Changing endpoint while waking must be rejected just like while connected.
    assert!(remotes.check(&config("first", 4002)).is_err());

    // Poll attempt 2 hits transient connection refused while host starts -> still "connecting".
    let attempt2 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt2));
        entry.directory = a.directory("connecting", "正在等待远端独占会话就绪…");
    }
    let transient = remotes.observe_at(
        "first",
        attempt2,
        a.directory("offline", "Windows Remote 连接已断开：connection refused"),
        t0 + Duration::from_secs(2),
    );
    assert!(transient.changed);
    let (gen2, delay2) = transient.reconnect.expect("steady wakeup poll");
    assert_eq!(delay2, EXCLUSIVE_WAKEUP_POLL_DELAY);
    assert!(remotes.should_reconnect("first", gen2));
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].status,
        "connecting"
    );

    // Once the host comes online, wakeup grace clears cleanly.
    let attempt3 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt3));
        entry.directory = a.directory("connecting", "正在等待远端独占会话就绪…");
    }
    assert!(
        remotes
            .observe_at(
                "first",
                attempt3,
                snapshot(&a, attempt3),
                t0 + Duration::from_secs(3),
            )
            .changed
    );
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].status,
        "online"
    );
    assert!(remotes.entry("first").unwrap().waking_until.is_none());

    // If wakeup grace expires without reaching online, status honestly falls back to offline.
    let attempt4 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt4));
        entry.directory = a.initial_directory();
    }
    let _ = remotes.observe_at(
        "first",
        attempt4,
        a.directory("offline", "application closed: waking exclusive session"),
        t0,
    );
    let attempt5 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt5));
        entry.directory = a.directory("connecting", "正在等待远端独占会话就绪…");
    }
    let expired = remotes.observe_at(
        "first",
        attempt5,
        a.directory("offline", "Windows Remote 连接已断开：timed out"),
        t0 + EXCLUSIVE_WAKEUP_GRACE + Duration::from_secs(1),
    );
    assert!(expired.changed);
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].status,
        "offline"
    );
    assert_eq!(expired.reconnect.unwrap().1, Duration::from_millis(1_000));
    assert!(remotes.entry("first").unwrap().waking_until.is_none());

    // Manual disconnect during wakeup immediately halts polling and shows offline.
    let attempt6 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt6));
        entry.directory = a.initial_directory();
    }
    let wake_before_cancel = remotes.observe_at(
        "first",
        attempt6,
        a.directory("offline", "application closed: waking exclusive session"),
        t0,
    );
    let (gen_before_cancel, _) = wake_before_cancel.reconnect.unwrap();
    remotes.disconnect("first", false).unwrap();
    assert!(!remotes.should_reconnect("first", gen_before_cancel));
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].status,
        "offline"
    );
    assert!(remotes.entry("first").unwrap().waking_until.is_none());

    // Permanent disconnect (local session active) during wakeup also halts immediately.
    remotes.set_desired_online("first", true).unwrap();
    let attempt7 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt7));
        entry.directory = a.initial_directory();
    }
    let _ = remotes.observe_at(
        "first",
        attempt7,
        a.directory("offline", "application closed: waking exclusive session"),
        t0,
    );
    let attempt8 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt8));
        entry.directory = a.directory("connecting", "正在等待远端独占会话就绪…");
    }
    let takeover = remotes.observe_at(
        "first",
        attempt8,
        a.directory("offline", "application closed: local session active"),
        t0 + Duration::from_secs(1),
    );
    assert!(takeover.reconnect.is_none());
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].status,
        "offline"
    );
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].description,
        "远端电脑正在本地使用此会话。"
    );
    assert!(remotes.entry("first").unwrap().waking_until.is_none());

    // Protocol version mismatch must halt auto-reconnect and surface a clear upgrade prompt.
    remotes.set_desired_online("first", true).unwrap();
    let attempt9 = remotes.allocate().unwrap();
    {
        let entry = remotes.entry_mut("first").unwrap();
        entry.session = Some(session(&a, attempt9));
        entry.directory = a.initial_directory();
    }
    let mismatch = remotes.observe_at(
        "first",
        attempt9,
        a.directory(
            "offline",
            "Windows Remote 连接已断开：connection failed: protocol version mismatch (client protocol v4): no application protocol",
        ),
        t0 + Duration::from_secs(2),
    );
    assert!(mismatch.reconnect.is_none());
    assert!(!remotes.entry("first").unwrap().desired_online);
    assert_eq!(
        remotes.entry("first").unwrap().directory.backends[0].description,
        "与宿主机协议版本不兼容，请将客户端与宿主机升级到一致版本后重试。"
    );
}
