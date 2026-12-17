//! Handshake state machine shared by both connection directions.
//!
//! Wire contract (must stay byte-compatible with panel/agentlink.js):
//!   client -> hello {t,v,agent?,serverId,ts,nonce(base64url)}
//!   server -> challenge {t,nonce(base64url)}
//!   client -> proof {t,proof(base64(auth1 HMAC))}
//!   server -> ready {t,proof(base64(auth2 HMAC))}
//! After `ready`, every application message is a binary AES-256-GCM frame
//! containing JSON `{t:'req'|'res'|'evt',...}`.

use crate::config::PROTOCOL_VERSION;
use crate::crypto::{
    compute_proof, derive_keys, random_nonce, verify_proof, Keys, NONCE_LEN,
};
use crate::transport::WsStream;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn decode_nonce_b64url(v: Option<&Value>) -> Result<[u8; NONCE_LEN]> {
    let s = v
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("nonce 长度错误"))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| anyhow!("nonce 长度错误"))?;
    if bytes.len() != NONCE_LEN {
        bail!("nonce 长度错误");
    }
    let mut out = [0u8; NONCE_LEN];
    out.copy_from_slice(&bytes);
    Ok(out)
}

async fn send_text(ws: &mut WsStream, s: String) -> Result<()> {
    ws.send(Message::Text(s.into())).await.context("发送失败")
}

async fn send_json(ws: &mut WsStream, v: &Value) -> Result<()> {
    send_text(ws, serde_json::to_string(v)?).await
}

async fn recv_json(ws: &mut WsStream) -> Result<Value> {
    match ws.next().await {
        Some(Ok(Message::Text(t))) => {
            serde_json::from_str(t.as_str()).context("握手消息不是合法 JSON")
        }
        Some(Ok(Message::Close(_))) | None => bail!("连接在握手期间关闭"),
        Some(Ok(_)) => bail!("握手阶段期望文本帧"),
        Some(Err(e)) => Err(e).context("读取握手消息失败"),
    }
}

/// Agent in `listen` mode: WS server, panel is the WS/handshake client.
pub async fn server_handshake(
    ws: &mut WsStream,
    server_id: &str,
    token: &[u8],
    timeout_ms: u64,
) -> Result<Keys> {
    let fut = async {
        // 1) wait hello
        let hello = recv_json(ws).await?;
        if hello.get("t").and_then(Value::as_str) != Some("hello") {
            bail!("期望 hello");
        }
        if hello.get("serverId").and_then(Value::as_str) != Some(server_id) {
            bail!("服务器 ID 不匹配");
        }
        let ts = hello.get("ts").and_then(Value::as_i64).unwrap_or(0);
        if (now_ms() - ts).abs() > 5 * 60 * 1000 {
            bail!("时钟偏差过大");
        }
        let nonce_c = decode_nonce_b64url(hello.get("nonce"))?;
        let nonce_p = random_nonce();
        send_json(
            ws,
            &json!({ "t": "challenge", "nonce": URL_SAFE_NO_PAD.encode(nonce_p) }),
        )
        .await?;
        let keys = derive_keys(token, &nonce_c, &nonce_p);

        // 2) wait proof and verify auth1
        let proof_msg = recv_json(ws).await?;
        if proof_msg.get("t").and_then(Value::as_str) != Some("proof") {
            bail!("期望 proof");
        }
        let got = STANDARD
            .decode(
                proof_msg
                    .get("proof")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
            .unwrap_or_default();
        verify_proof(&keys.k_proof, "auth1", &nonce_c, &nonce_p, &got, "面板")?;
        send_json(
            ws,
            &json!({
                "t": "ready",
                "proof": STANDARD.encode(compute_proof(&keys.k_proof, "auth2", &nonce_c, &nonce_p)),
            }),
        )
        .await?;
        Ok::<Keys, anyhow::Error>(keys)
    };
    timeout(Duration::from_millis(timeout_ms), fut)
        .await
        .map_err(|_| anyhow!("握手超时"))?
}

/// Agent in `connect` mode: WS client, panel is the WS/handshake server.
pub async fn client_handshake(
    ws: &mut WsStream,
    server_id: &str,
    token: &[u8],
    timeout_ms: u64,
) -> Result<Keys> {
    let fut = async {
        let nonce_c = random_nonce();
        send_json(
            ws,
            &json!({
                "t": "hello",
                "v": 1,
                "agent": PROTOCOL_VERSION,
                "serverId": server_id,
                "ts": now_ms(),
                "nonce": URL_SAFE_NO_PAD.encode(nonce_c),
            }),
        )
        .await?;

        let challenge = recv_json(ws).await?;
        if challenge.get("t").and_then(Value::as_str) != Some("challenge") {
            bail!("期望 challenge");
        }
        let nonce_p = decode_nonce_b64url(challenge.get("nonce"))?;
        let keys = derive_keys(token, &nonce_c, &nonce_p);
        send_json(
            ws,
            &json!({
                "t": "proof",
                "proof": STANDARD.encode(compute_proof(&keys.k_proof, "auth1", &nonce_c, &nonce_p)),
            }),
        )
        .await?;

        let ready = recv_json(ws).await?;
        if ready.get("t").and_then(Value::as_str) != Some("ready") {
            let raw = ready.to_string();
            bail!("握手失败：{}", raw.chars().take(80).collect::<String>());
        }
        let got = STANDARD
            .decode(ready.get("proof").and_then(Value::as_str).unwrap_or(""))
            .unwrap_or_default();
        verify_proof(&keys.k_proof, "auth2", &nonce_c, &nonce_p, &got, "面板")?;
        Ok::<Keys, anyhow::Error>(keys)
    };
    timeout(Duration::from_millis(timeout_ms), fut)
        .await
        .map_err(|_| anyhow!("握手超时"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64url_nonce_decoder_rejects_wrong_lengths_and_bad_base64() {
        assert!(decode_nonce_b64url(Some(&json!(URL_SAFE_NO_PAD.encode([7u8; 16])))).is_ok());
        assert!(decode_nonce_b64url(Some(&json!(URL_SAFE_NO_PAD.encode([7u8; 15])))).is_err());
        assert!(decode_nonce_b64url(Some(&json!("@@@@"))).is_err());
        assert!(decode_nonce_b64url(None).is_err());
    }

    #[test]
    fn protocol_version_matches_node_agent() {
        assert!(PROTOCOL_VERSION.starts_with("BlockNexus/"));
    }
}
