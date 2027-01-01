use super::*;
use anyremote_session::{
    Identity, Server,
    exchange::{FileItem, Request},
};

#[tokio::test]
async fn a_truncated_file_invalid_digest_and_cancelled_send_leave_a_reusable_quic_connection()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    anyremote_session::generate_identity_pair(dir.path())?;
    let endpoint = Server::bind(
        "127.0.0.1:0".parse()?,
        &Identity::load(&dir.path().join("server.json"))?,
    )?;
    let identity = Identity::load(&dir.path().join("client.json"))?;
    let (host, viewer) = tokio::try_join!(
        endpoint.accept(),
        anyremote_session::connect(endpoint.local_addr()?, &identity)
    )?;
    let run_server = async {
        for id in 1..=4 {
            let mut stream = Stream::accept(&host.connection).await?;
            let req = stream.request().await?;
            ensure!(req.operation == id && req.attachment == 17, "wrong request");
            write_message(&mut stream.send, &Status::Ready).await?;
            let data = receive(&mut stream).await;
            if id == 4 {
                ensure!(
                    matches!(data?,Received::Text(t) if t=="恢复 🎶"),
                    "lost Unicode payload"
                );
                ack(&mut stream, Status::Done).await?;
                stream.complete();
            } else {
                ensure!(data.is_err(), "partial/cancelled content published");
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let run_client = async {
        for id in 1..=4 {
            let req = Request {
                operation: id,
                attachment: 17,
                direction: Direction::Push,
                drop_client_point: None,
            };
            let mut stream = Stream::open(&viewer.connection, req).await?;
            expect(&mut stream, Status::Ready).await?;
            match id {
                1 | 2 => {
                    write_message(
                        &mut stream.send,
                        &Manifest::Files {
                            directories: Vec::new(),
                            files: vec![FileItem {
                                name: "sample.txt".into(),
                                size: 3,
                            }],
                        },
                    )
                    .await?;
                    if id == 1 {
                        stream.send.write_all(&[1]).await?;
                    } else {
                        stream.send.write_all(&[1; 35]).await?;
                        stream.send.finish()?;
                        assert!(read_message::<_, Status>(&mut stream.recv).await.is_err());
                    }
                }
                3 => {
                    let scope = Scope::default();
                    let result = send(
                        &mut stream,
                        Source::Text("cancelled".into()),
                        &scope,
                        async || {
                            scope.cancel();
                            Ok(())
                        },
                    )
                    .await;
                    assert!(result.is_err());
                }
                4 => {
                    send(
                        &mut stream,
                        Source::Text("恢复 🎶".into()),
                        &Scope::default(),
                        async || Ok(()),
                    )
                    .await?;
                    expect(&mut stream, Status::Done).await?;
                    stream.end().await?;
                    stream.complete();
                }
                _ => unreachable!(),
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(run_server, run_client)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn image_and_recursive_folder_transfers_preserve_pixels_and_nested_tree() -> Result<()> {
    let dir = tempfile::tempdir()?;
    anyremote_session::generate_identity_pair(dir.path())?;
    let endpoint = Server::bind(
        "127.0.0.1:0".parse()?,
        &Identity::load(&dir.path().join("server.json"))?,
    )?;
    let identity = Identity::load(&dir.path().join("client.json"))?;
    let (host, viewer) = tokio::try_join!(
        endpoint.accept(),
        anyremote_session::connect(endpoint.local_addr()?, &identity)
    )?;

    let rgba = vec![
        240, 10, 20, 255, 10, 240, 20, 128, // row 0
        30, 40, 250, 64, 255, 255, 0, 255, // row 1
    ];
    let expected_rgba = rgba.clone();
    let image = image_codec::encode_png(2, 2, rgba)?;

    let folder = dir.path().join("工程目录");
    std::fs::create_dir(&folder)?;
    std::fs::create_dir(folder.join("空目录"))?;
    std::fs::create_dir(folder.join("src"))?;
    std::fs::write(folder.join("src").join("main.rs"), b"fn main() {}\n")?;
    std::fs::write(folder.join("README.md"), "说明 🧪".as_bytes())?;
    let batch = files::sources(vec![folder])?;

    let run_server = async {
        // 1. Image push
        let mut s1 = Stream::accept(&host.connection).await?;
        let r1 = s1.request().await?;
        ensure!(r1.operation == 1 && r1.drop_client_point.is_none());
        write_message(&mut s1.send, &Status::Ready).await?;
        let Received::Image(received_img) = receive(&mut s1).await? else {
            anyhow::bail!("expected Received::Image");
        };
        ensure!(
            (received_img.width, received_img.height) == (2, 2)
                && received_img.rgba == expected_rgba,
            "transferred image RGBA mismatch"
        );
        ack(&mut s1, Status::Done).await?;
        s1.complete();

        // 2. Recursive folder drop push
        let mut s2 = Stream::accept(&host.connection).await?;
        let r2 = s2.request().await?;
        ensure!(r2.operation == 2 && r2.drop_client_point == Some([120, 85]));
        write_message(&mut s2.send, &Status::Ready).await?;
        let Received::Files(staged) = receive(&mut s2).await? else {
            anyhow::bail!("expected Received::Files");
        };
        ensure!(
            staged.paths.len() == 1
                && staged.paths[0].file_name().and_then(|n| n.to_str()) == Some("工程目录"),
            "top-level staged path mismatch"
        );
        ensure!(
            staged.paths[0].join("空目录").is_dir()
                && std::fs::read(staged.paths[0].join("src").join("main.rs"))? == b"fn main() {}\n"
                && std::fs::read_to_string(staged.paths[0].join("README.md"))? == "说明 🧪",
            "staged recursive folder contents mismatch"
        );
        ack(&mut s2, Status::Done).await?;
        s2.complete();
        Ok::<(), anyhow::Error>(())
    };

    let run_client = async {
        let mut c1 = Stream::open(
            &viewer.connection,
            Request {
                attachment: 5,
                operation: 1,
                direction: Direction::Push,
                drop_client_point: None,
            },
        )
        .await?;
        expect(&mut c1, Status::Ready).await?;
        send(
            &mut c1,
            Source::Image(image),
            &Scope::default(),
            async || Ok(()),
        )
        .await?;
        expect(&mut c1, Status::Done).await?;
        c1.end().await?;
        c1.complete();

        let mut c2 = Stream::open(
            &viewer.connection,
            Request {
                attachment: 5,
                operation: 2,
                direction: Direction::Push,
                drop_client_point: Some([120, 85]),
            },
        )
        .await?;
        expect(&mut c2, Status::Ready).await?;
        send(
            &mut c2,
            Source::Files(batch),
            &Scope::default(),
            async || Ok(()),
        )
        .await?;
        expect(&mut c2, Status::Done).await?;
        c2.end().await?;
        c2.complete();
        Ok::<(), anyhow::Error>(())
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(run_server, run_client)
    })
    .await??;
    Ok(())
}

#[test]
fn user_cancellation_before_commit_prevents_publication_after_commit_it_waits_for_ack() {
    let cancelled = Scope::default();
    cancelled.cancel();
    assert!(cancelled.begin_publication().is_err());
    let committed = Scope::default();
    committed.begin_publication().unwrap();
    committed.cancel();
    assert!(!*committed.signal.borrow());
    committed.revoke();
    assert!(*committed.signal.borrow());
}

#[tokio::test]
async fn compressed_arx2_round_trips_files_text_and_empty_files_with_uncompressed_sha256()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    anyremote_session::generate_identity_pair(dir.path())?;
    let endpoint = Server::bind(
        "127.0.0.1:0".parse()?,
        &Identity::load(&dir.path().join("server.json"))?,
    )?;
    let identity = Identity::load(&dir.path().join("client.json"))?;
    let (host, viewer) = tokio::try_join!(
        endpoint.accept(),
        anyremote_session::connect(endpoint.local_addr()?, &identity)
    )?;

    let folder = dir.path().join("arx2_dir");
    std::fs::create_dir(&folder)?;
    let big_log = "2027-01-01 INFO anyremote compressed file transfer test 测试日志\n"
        .repeat(2500)
        .into_bytes();
    let mut random_bin = Vec::with_capacity(80_000);
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..80_000 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        random_bin.push((seed >> 33) as u8);
    }
    std::fs::write(folder.join("log.txt"), &big_log)?;
    std::fs::write(folder.join("random.bin"), &random_bin)?;
    std::fs::write(folder.join("empty.txt"), b"")?;
    let batch = files::sources(vec![folder])?;
    let long_text = "压缩剪贴板正文 payload 0123456789\n".repeat(3000);
    let expected_text = long_text.clone();
    let expected_log = big_log.clone();
    let expected_random = random_bin.clone();

    let run_server = async {
        // 1. ARX2 compressed files push
        let mut s1 = Stream::accept(&host.connection).await?;
        let r1 = s1.request().await?;
        ensure!(r1.operation == 10 && s1.is_compressed());
        write_message(&mut s1.send, &Status::Ready).await?;
        let Received::Files(staged) = receive(&mut s1).await? else {
            anyhow::bail!("expected Received::Files");
        };
        let root = &staged.paths[0];
        ensure!(std::fs::read(root.join("log.txt"))? == expected_log);
        ensure!(std::fs::read(root.join("random.bin"))? == expected_random);
        ensure!(std::fs::read(root.join("empty.txt"))?.is_empty());
        ack(&mut s1, Status::Done).await?;
        s1.complete();

        // 2. ARX2 compressed text push
        let mut s2 = Stream::accept(&host.connection).await?;
        let r2 = s2.request().await?;
        ensure!(r2.operation == 11 && s2.is_compressed());
        write_message(&mut s2.send, &Status::Ready).await?;
        let Received::Text(got_text) = receive(&mut s2).await? else {
            anyhow::bail!("expected Received::Text");
        };
        ensure!(got_text == expected_text);
        ack(&mut s2, Status::Done).await?;
        s2.complete();
        Ok::<(), anyhow::Error>(())
    };

    let run_client = async {
        let mut c1 = Stream::open_with_compression(
            &viewer.connection,
            Request {
                attachment: 7,
                operation: 10,
                direction: Direction::Push,
                drop_client_point: None,
            },
            true,
        )
        .await?;
        expect(&mut c1, Status::Ready).await?;
        send(
            &mut c1,
            Source::Files(batch),
            &Scope::default(),
            async || Ok(()),
        )
        .await?;
        expect(&mut c1, Status::Done).await?;
        c1.end().await?;
        c1.complete();

        let mut c2 = Stream::open_with_compression(
            &viewer.connection,
            Request {
                attachment: 7,
                operation: 11,
                direction: Direction::Push,
                drop_client_point: None,
            },
            true,
        )
        .await?;
        expect(&mut c2, Status::Ready).await?;
        send(
            &mut c2,
            Source::Text(long_text),
            &Scope::default(),
            async || Ok(()),
        )
        .await?;
        expect(&mut c2, Status::Done).await?;
        c2.end().await?;
        c2.complete();
        Ok::<(), anyhow::Error>(())
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(run_server, run_client)
    })
    .await??;
    Ok(())
}
