//! Self-contained handshake + encrypted-roundtrip test (no Node required).
//! The real wire-compatibility check against the Node panel lives in
//! `tools/panel-smoke.js` / `tools/panel-connect-smoke.js`.

use blocknexus_agent::crypto::{Opener, Sealer};
use blocknexus_agent::protocol;
use blocknexus_agent::transport::{self, BoxedStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn ws_handshake_and_encrypted_request_roundtrip() {
    transport::install_crypto_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let token = b"BlockNexus-rust-handshake-test-token".to_vec();
    let server_token = token.clone();

    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let stream: BoxedStream = Box::new(tcp);
        let mut ws = transport::accept_ws(stream).await.unwrap();
        let keys = protocol::server_handshake(&mut ws, "srv_test", &server_token, 5000)
            .await
            .unwrap();

        // panel -> agent uses kP2A
        let mut opener = Opener::new(&keys.k_p2a);
        let mut sealer = Sealer::new(&keys.k_a2p);
        let msg = match ws.next().await.unwrap().unwrap() {
            Message::Binary(data) => opener.open(&data).unwrap(),
            _ => panic!("expected binary frame"),
        };
        let req: Value = serde_json::from_slice(&msg).unwrap();
        assert_eq!(req["t"], "req");
        assert_eq!(req["action"], "ping");
        let id = req["id"].clone();
        let response = json!({ "t": "res", "id": id, "ok": true, "result": { "pong": true } });
        let frame = sealer.seal(&serde_json::to_vec(&response).unwrap());
        ws.send(Message::Binary(frame.into())).await.unwrap();
        keys
    });

    let url = url::Url::parse(&format!("ws://{addr}/agent/ws")).unwrap();
    let mut ws = transport::connect_ws(&url, false).await.unwrap();
    let keys = protocol::client_handshake(&mut ws, "srv_test", &token, 5000)
        .await
        .unwrap();

    let mut sealer = Sealer::new(&keys.k_p2a);
    let mut opener = Opener::new(&keys.k_a2p);
    let frame = sealer.seal(br#"{"t":"req","id":"r1","action":"ping","params":{}}"#);
    ws.send(Message::Binary(frame.into())).await.unwrap();

    let reply = match ws.next().await.unwrap().unwrap() {
        Message::Binary(data) => opener.open(&data).unwrap(),
        other => panic!("expected binary response, got {other:?}"),
    };
    let value: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(value["t"], "res");
    assert_eq!(value["id"], "r1");
    assert_eq!(value["ok"], true);
    assert_eq!(value["result"]["pong"], true);

    let _ = ws.close(None).await;
    let _server_keys = server.await.unwrap();
}

#[tokio::test]
async fn wrong_token_is_rejected_by_handshake_verification() {
    transport::install_crypto_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let stream: BoxedStream = Box::new(tcp);
        let mut ws = transport::accept_ws(stream).await.unwrap();
        protocol::server_handshake(&mut ws, "srv_test", b"correct-token", 1500).await
    });
    let url = url::Url::parse(&format!("ws://{addr}/agent/ws")).unwrap();
    let mut ws = transport::connect_ws(&url, false).await.unwrap();
    let client = protocol::client_handshake(&mut ws, "srv_test", b"wrong-token", 1500).await;
    assert!(client.is_err());
    assert!(server.await.unwrap().is_err());
}
