use super::*;

fn binding() -> Binding {
    Binding {
        run_id: "142e5db4-e2bf-4ef4-91a8-7ff1e6335603".into(),
        generation: 17,
        target_session_id: 2,
        target_logon_time_100ns: 900,
        target_authentication_id: 901,
        user_sid: "S-1-5-21-1".into(),
        controller_pid: 80,
        controller_created_100ns: 1000,
    }
}

#[test]
fn empty_and_truncated_records_do_not_prove_close() {
    let expected = binding();
    assert_eq!(decode(&[], &expected).unwrap(), None);
    let bytes = Closed {
        binding: expected.clone(),
        provider_pid: 90,
        provider_created_100ns: 1100,
    }
    .encode()
    .unwrap();
    for end in 1..bytes.len() {
        assert!(
            decode(&bytes[..end], &expected).is_err(),
            "accepted prefix {end}"
        );
    }
    assert!(decode(&vec![b' '; MAX_BYTES + 1], &expected).is_err());
    assert!(decode(&bytes, &expected).unwrap().is_some());
}

#[test]
fn close_proof_cannot_cross_run_logon_or_controller_incarnation() {
    let expected = binding();
    for mutate in [
        (|b: &mut Binding| b.run_id.replace_range(..1, "2")) as fn(&mut Binding),
        |b| b.generation += 1,
        |b| b.target_session_id += 1,
        |b| b.target_logon_time_100ns += 1,
        |b| b.target_authentication_id += 1,
        |b| b.user_sid.push('1'),
        |b| b.controller_pid += 1,
        |b| b.controller_created_100ns += 1,
    ] {
        let mut foreign = expected.clone();
        mutate(&mut foreign);
        let bytes = Closed {
            binding: foreign,
            provider_pid: 90,
            provider_created_100ns: 1100,
        }
        .encode()
        .unwrap();
        assert!(decode(&bytes, &expected).is_err());
    }
}

#[test]
fn non_close_status_and_unknown_fields_cannot_be_promoted_to_proof() {
    let expected = binding();
    let receipt = Closed {
        binding: expected.clone(),
        provider_pid: 90,
        provider_created_100ns: 1100,
    };
    let mut value = serde_json::to_value(receipt).unwrap();
    value["status"] = "failed".into();
    assert!(decode(&serde_json::to_vec(&value).unwrap(), &expected).is_err());
    assert!(decode(br#"{"callback":"Connection.Close"}"#, &expected).is_err());
}

#[test]
fn receipt_without_original_authentication_id_is_not_close_proof() {
    let expected = binding();
    let receipt = Closed {
        binding: expected.clone(),
        provider_pid: 90,
        provider_created_100ns: 1100,
    };
    let mut value = serde_json::to_value(receipt).unwrap();
    value["binding"]
        .as_object_mut()
        .unwrap()
        .remove("target_authentication_id");
    assert!(decode(&serde_json::to_vec(&value).unwrap(), &expected).is_err());
}

#[cfg(windows)]
#[test]
fn retained_close_writer_flushes_and_survives_last_handle_release() {
    let directory = std::env::temp_dir().join(format!(
        "anyremote-receipt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join(FILE_NAME);
    std::fs::File::create_new(&path).unwrap();
    let expected = binding();
    let writer = Writer::open(&path, expected.clone()).unwrap();
    assert!(read(&path, &expected).unwrap().is_none());
    assert!(Writer::open(&path, expected.clone()).is_err());
    writer.closed().unwrap();
    writer.closed().unwrap();
    let before = read(&path, &expected).unwrap().unwrap();
    drop(writer);
    assert_eq!(read(&path, &expected).unwrap(), Some(before));
    assert!(Writer::open(&path, expected).is_err());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(directory).unwrap();
}
