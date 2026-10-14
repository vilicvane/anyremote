use super::*;

fn frame(sequence: u64, keyframe: bool, bytes: usize) -> Arc<Frame> {
    Arc::new(Frame {
        meta: json!({"codec":"h264","generation":1,"codec_generation":1,
            "codec_sequence":sequence,"seq":sequence,"is_keyframe":keyframe}),
        payload: vec![0; bytes],
    })
}

#[test]
fn initial_wait_preserves_first_frame_grace_and_burst_is_fifo() {
    let queue = VideoQueue::default();
    assert!(!queue.needs_keyframe());
    assert!(queue.take_notice().is_none());
    queue.allow_generation(1);
    for sequence in 1..=3 {
        queue.push(frame(sequence, sequence == 1, 8));
    }
    for sequence in 1..=3 {
        let next = queue.next().unwrap();
        assert_eq!(next.frame.meta["codec_sequence"], sequence);
        assert_eq!(next.reset_decoder, sequence == 1);
    }
    assert_eq!(queue.state.lock().unwrap().bytes, 0);
}

#[test]
fn overflow_clears_the_chain_and_losing_queued_idr_creates_new_revision() {
    let mut queue = State::default();
    queue.generation = Some(1);
    queue.push(frame(1, true, 8));
    let first = queue.pop().unwrap();
    for sequence in 2..=6 {
        queue.push(frame(sequence, false, 8));
    }
    assert!(queue.pop().is_none());
    assert_eq!(queue.dropped, 5);
    assert!(queue.waiting_keyframe && queue.recovery_needed);
    assert_eq!(queue.revision, first.revision + 1);

    queue.push(frame(7, true, 8));
    for sequence in 8..=10 {
        queue.push(frame(sequence, false, 8));
    }
    assert_eq!(queue.revision, first.revision + 2);
    assert_eq!(queue.dropped, 9);
    assert!(queue.pop().is_none());
    queue.push(frame(11, true, 8));
    queue.push(frame(12, false, 8));
    let idr = queue.pop().unwrap();
    assert_eq!(idr.frame.meta["seq"], 11);
    assert!(idr.reset_decoder);
    assert_eq!(queue.pop().unwrap().frame.meta["seq"], 12);
}

#[test]
fn overflow_arriving_idr_is_kept_and_byte_budget_is_independent_of_count() {
    let mut queue = State::default();
    queue.generation = Some(1);
    queue.push(frame(1, true, 8));
    queue.push(frame(2, false, 8));
    queue.push(frame(3, false, 8));
    queue.push(frame(4, true, 8));
    let idr = queue.pop().unwrap();
    assert_eq!(idr.frame.meta["seq"], 4);
    assert!(idr.reset_decoder);
    assert_eq!(queue.dropped, 3);

    queue.push(frame(5, false, 12 * 1024 * 1024));
    queue.push(frame(6, false, 12 * 1024 * 1024));
    assert_eq!(queue.bytes, 0);
    assert_eq!(queue.dropped, 5);
    assert!(queue.pop().is_none());
}

#[test]
fn generation_or_sequence_gap_discards_predictions_until_new_idr() {
    let mut queue = State::default();
    queue.generation = Some(1);
    queue.push(frame(1, true, 8));
    queue.pop().unwrap();
    queue.push(frame(3, false, 8));
    assert!(queue.pop().is_none());
    queue.push(frame(4, true, 8));
    assert!(queue.pop().unwrap().reset_decoder);
    let mut next = frame(5, false, 8);
    Arc::get_mut(&mut next).unwrap().meta["codec_generation"] = json!(2);
    queue.push(next);
    assert!(queue.pop().is_none());
    assert!(queue.recovery_needed);
}

#[test]
fn stale_idr_and_duplicate_p_do_not_reset_a_newer_chain() {
    let mut queue = State::default();
    queue.generation = Some(1);
    queue.push(frame(10, true, 8));
    queue.pop().unwrap();
    queue.push(frame(11, false, 8));
    let revision = queue.revision;
    queue.push(frame(11, false, 8));
    queue.push(frame(1, true, 8));
    let mut older_generation = frame(900, true, 8);
    Arc::get_mut(&mut older_generation).unwrap().meta["generation"] = json!(0);
    queue.push(older_generation);
    assert_eq!(queue.revision, revision);
    assert!(!queue.recovery_needed);
    assert_eq!(queue.frames.len(), 1);
    assert_eq!(queue.pop().unwrap().frame.meta["seq"], 11);
    queue.push(frame(12, false, 8));
    assert!(!queue.pop().unwrap().reset_decoder);
    queue.recover("new forward loss");
    queue.push(frame(10, true, 8));
    assert!(queue.pop().is_none());
    queue.push(frame(13, true, 8));
    assert!(queue.pop().unwrap().reset_decoder);
}

#[test]
fn loss_during_decode_rejects_late_idr_and_p_cannot_clear_recovery() {
    let queue = VideoQueue::default();
    queue.allow_generation(1);
    queue.push(frame(1, true, 8));
    let old = queue.next().unwrap();
    queue.invalidate("test loss during IDR decode");
    assert!(
        !queue.decoded(old.revision, true, &old.frame.meta, || panic!(
            "stale IDR published"
        ))
    );
    let revision = queue.state.lock().unwrap().revision;
    assert!(!queue.decoded(revision, false, &json!({}), || panic!("P cleared recovery")));
    assert!(queue.needs_keyframe());
    queue.push(frame(2, true, 8));
    let idr = queue.next().unwrap();
    assert!(queue.decoded(idr.revision, true, &idr.frame.meta, || {}));
    assert!(!queue.needs_keyframe());
    // A latest output P remains proof of the IDR-established revision.
    assert!(queue.decoded(idr.revision, false, &json!({"seq":3}), || {}));
    assert!(queue.is_current(idr.revision));
    assert!(
        !queue.media_loss(&json!({"event":"media_loss"}), |last| last.unwrap()["seq"]
            == 3)
    );
    assert!(queue.is_current(idr.revision));
    assert!(queue.media_loss(&json!({"event":"media_loss"}), |_| false));
    assert!(!queue.is_current(idr.revision));
}

#[test]
fn stopped_queue_drops_inputs_and_wakes_blocked_consumer() {
    let queue = Arc::new(VideoQueue::default());
    let input = queue.clone();
    let consumer = std::thread::spawn(move || input.next());
    queue.stop();
    assert!(consumer.join().unwrap().is_none());
    queue.push(frame(1, true, 8));
    assert!(queue.next().is_none());
    assert_eq!(queue.state.lock().unwrap().bytes, 0);
}
