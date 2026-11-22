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
            };
            let mut stream = Stream::open(&viewer.connection, req).await?;
            expect(&mut stream, Status::Ready).await?;
            match id {
                1 | 2 => {
                    write_message(
                        &mut stream.send,
                        &Manifest::Files {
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
