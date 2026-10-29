use super::*;

fn attempt() -> Attempt {
    Attempt {
        version: VERSION,
        nonce: "a".repeat(64),
        host: peer::ProcessIdentity {
            pid: 100,
            created_100ns: 1000,
            image: r"C:\host.exe".into(),
        },
        bootstrap: peer::ProcessIdentity {
            pid: 200,
            created_100ns: 2000,
            image: r"C:\helper.exe".into(),
        },
    }
}

fn owner() -> Owner {
    Owner {
        attempt: attempt(),
        owner: peer::ProcessIdentity {
            pid: 300,
            created_100ns: 3000,
            image: r"C:\helper.exe".into(),
        },
    }
}

#[test]
fn phase_checks_reject_duplicates_and_out_of_order_records() {
    let attempt = attempt();
    let owner = owner();
    assert!(
        HostFrame::StartOwner(attempt.clone())
            .start(&attempt)
            .is_ok()
    );
    assert!(
        HostFrame::OwnerAdopted(owner.clone())
            .adopted(&owner)
            .is_ok()
    );
    assert!(
        HostFrame::OwnerAdopted(owner.clone())
            .start(&attempt)
            .is_err()
    );
    assert!(HostFrame::StartOwner(attempt).adopted(&owner).is_err());
}

#[test]
fn every_claim_is_bound_to_the_native_attempt_and_owner() {
    let expected = owner();
    let mutations: [fn(&mut Owner); 11] = [
        |o| o.attempt.version += 1,
        |o| o.attempt.nonce.replace_range(0..1, "b"),
        |o| o.attempt.host.pid += 1,
        |o| o.attempt.host.created_100ns += 1,
        |o| o.attempt.host.image = r"C:\foreign.exe".into(),
        |o| o.attempt.bootstrap.pid += 1,
        |o| o.attempt.bootstrap.created_100ns += 1,
        |o| o.attempt.bootstrap.image = r"C:\foreign.exe".into(),
        |o| o.owner.pid += 1,
        |o| o.owner.created_100ns += 1,
        |o| o.owner.image = r"C:\foreign.exe".into(),
    ];
    for mutate in mutations {
        let mut wrong = expected.clone();
        mutate(&mut wrong);
        assert!(HostFrame::OwnerAdopted(wrong).adopted(&expected).is_err());
    }
}

#[test]
fn closed_schema_rejects_unknown_fields_and_cross_role_frames() {
    let start = serde_json::to_value(HostFrame::StartOwner(attempt())).unwrap();
    assert!(serde_json::from_value::<BootstrapFrame>(start.clone()).is_err());
    for location in ["", "/data", "/data/host"] {
        let mut wrong = start.clone();
        wrong
            .pointer_mut(location)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("foreign".into(), true.into());
        assert!(serde_json::from_value::<HostFrame>(wrong).is_err());
    }
    let created = serde_json::to_value(BootstrapFrame::OwnerCreated(owner())).unwrap();
    assert!(serde_json::from_value::<HostFrame>(created).is_err());
}

#[test]
fn activation_write_cutoff_precedes_authenticated_bootstrap_expiry() {
    // Native connect invocation precedes the corresponding authenticated accept.
    // Delayed preparation/notification must not move H's earlier sampled origin.
    for acceptance_delay in [0_u64, 1, 10_000, 14_999] {
        let host_origin = 500_000;
        let bootstrap_origin = host_origin + acceptance_delay;
        let last_host_write = host_origin + HOST_ACTIVATION_MS + 5_000;
        let bootstrap_expiry = bootstrap_origin + BOOTSTRAP_PARK_MS;
        assert!(last_host_write + 10_000 <= bootstrap_expiry);
    }
}

#[tokio::test]
async fn cancellation_guard_is_armed_until_explicit_transfer() {
    let nonce = format!(
        "{:016x}{:032x}{:016x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        1
    );
    let current = peer::Peer::current().unwrap();
    let event = transport::Event::create(
        &nonce,
        transport::EventKind::Revoke,
        &current.token().logon_sid,
    )
    .unwrap();
    let read_only = transport::Event::open(&nonce, transport::EventKind::Revoke).unwrap();
    assert!(read_only.signal().is_err());
    assert!(!event.is_signaled().unwrap());
    let expired = Deadline(tokio::time::Instant::now() - Duration::from_secs(1));
    assert!(
        expired
            .step(async { Ok(()) }, &read_only, &current, None)
            .await
            .is_err()
    );
    let guard = RevokeOnDrop::new(event.clone());
    assert!(!event.is_signaled().unwrap());
    drop(guard);
    assert!(event.is_signaled().unwrap());
    let unrevoked = transport::Event::create(
        &nonce,
        transport::EventKind::Ready,
        &current.token().logon_sid,
    )
    .unwrap();
    let mut successful = RevokeOnDrop::new(unrevoked.clone());
    successful.disarm();
    drop(successful);
    assert!(!unrevoked.is_signaled().unwrap());
    // The guard never resets an irreversible event, even when disarmed.
    let mut transferred = RevokeOnDrop::new(event.clone());
    transferred.disarm();
    drop(transferred);
    assert!(event.is_signaled().unwrap());
}
