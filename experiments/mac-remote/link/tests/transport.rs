use anyremote_mac_link::{
    client::Client,
    framing,
    identity::{self, Identity},
    transport,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn mutual_tls_control_roundtrip_and_disconnect() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("pair");
        identity::generate(&directory).unwrap();
        assert!(identity::generate(&directory).is_err());
        let server = Identity::load(&directory.join("server.json")).unwrap();
        let client = Identity::load(&directory.join("client.json")).unwrap();
        let endpoint = quinn::Endpoint::server(
            server.server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut receive) = connection.accept_bi().await.unwrap();
            assert_eq!(
                framing::read_json(&mut receive).await.unwrap()["version"],
                1
            );
            framing::write_json(&mut send, &json!({"event":"link_ready"}))
                .await
                .unwrap();
            let request = framing::read_json(&mut receive).await.unwrap();
            assert_eq!(request["op"], "claim");
            framing::write_json(
                &mut send,
                &json!({"id":request["id"],"ok":true,"result":{"epoch":7,"control_generation":2}}),
            )
            .await
            .unwrap();
            connection.closed().await;
        });
        let mut connection = Client::connect(address, &client, Arc::new(|| {}))
            .await
            .unwrap();
        assert_eq!(
            connection.events.recv().await.unwrap()["event"],
            "link_ready"
        );
        connection
            .send(json!({"id":1,"op":"claim","control_generation":2}))
            .unwrap();
        assert_eq!(
            connection.events.recv().await.unwrap()["result"]["epoch"],
            7
        );
        connection.close();
        task.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unrelated_authority_is_rejected() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let temporary = tempfile::tempdir().unwrap();
        let trusted = temporary.path().join("trusted");
        let other = temporary.path().join("other");
        identity::generate(&trusted).unwrap();
        identity::generate(&other).unwrap();
        let server = Identity::load(&trusted.join("server.json")).unwrap();
        let client = Identity::load(&other.join("client.json")).unwrap();
        let endpoint = quinn::Endpoint::server(
            server.server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap();
        let task = tokio::spawn(async move {
            assert!(endpoint.accept().await.unwrap().await.is_err());
        });
        assert!(transport::connect(address, &client).await.is_err());
        task.await.unwrap();
    })
    .await
    .unwrap();
}
