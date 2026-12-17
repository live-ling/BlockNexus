//! Rust Agent M1: protocol-compatible connection lifecycle and basic RPC.
//!
//! Supported RPCs in this first vertical slice:
//!   ping, sys.info, sys.stats, instance.list
//! All other Node-Agent RPCs report `未知操作: <action>` until later milestones.

use crate::config::{self, Config};
use crate::crypto::{Keys, Opener, Sealer};
use crate::instance::InstanceManager;
use crate::protocol;
use crate::system;
use crate::transport::{self, BoxedStream, WsStream};
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const HANDSHAKE_TIMEOUT_MS: u64 = 15_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn log(msg: impl AsRef<str>) {
    println!("{}", msg.as_ref());
}

pub struct Agent {
    pub cfg: Config,
    token_bytes: Vec<u8>,
    started: Instant,
    pub manager: Arc<InstanceManager>,
}

impl Agent {
    pub fn new(cfg: Config) -> Result<Self> {
        let token_bytes = URL_SAFE_NO_PAD
            .decode(cfg.token.trim().trim_end_matches('='))
            .context("token 不是合法的 base64url")?;
        let (events, _) = broadcast::channel(2048);
        let manager = InstanceManager::new(cfg.instances.clone(), events)?;
        Ok(Self {
            cfg,
            token_bytes,
            started: Instant::now(),
            manager,
        })
    }

    pub async fn run(self: Arc<Self>) -> Result<()> {
        if let Some(port) = self.cfg.listen {
            self.clone().run_listen(port).await
        } else {
            self.run_connect().await
        }
    }

    async fn run_listen(self: Arc<Self>, port: u16) -> Result<()> {
        let acceptor = if let Some(tls) = &self.cfg.tls {
            Some(transport::tls_acceptor(&tls.cert, &tls.key)?)
        } else {
            None
        };
        let listener = TcpListener::bind(("0.0.0.0", port))
            .await
            .with_context(|| format!("监听 {port} 失败"))?;
        let scheme = if self.cfg.tls.is_some() { "wss" } else { "ws" };
        log(format!(
            "✓ 已监听 {port} 端口{}，等待面板连接（{scheme}://<本机IP>:{port}/agent/ws）",
            if self.cfg.tls.is_some() { "（TLS）" } else { "" }
        ));

        let active: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("accept 失败: {e}");
                    continue;
                }
            };
            let _ = tcp.set_nodelay(true);
            let agent = Arc::clone(&self);
            let acceptor = acceptor.clone();
            let active = Arc::clone(&active);
            tokio::spawn(async move {
                let stream: Result<BoxedStream> = async {
                    if let Some(acc) = acceptor {
                        let tls = acc.accept(tcp).await.context("TLS 接受失败")?;
                        Ok(Box::new(tls) as BoxedStream)
                    } else {
                        Ok(Box::new(tcp) as BoxedStream)
                    }
                }
                .await;
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("TLS 连接失败: {e}");
                        return;
                    }
                };
                let mut ws = match transport::accept_ws(stream).await {
                    Ok(w) => w,
                    Err(e) => {
                        eprintln!("WS 升级失败: {e}");
                        return;
                    }
                };
                log(format!("面板接入（来自 {peer}），开始 token 握手"));
                let keys = match protocol::server_handshake(
                    &mut ws,
                    &agent.cfg.id,
                    &agent.token_bytes,
                    HANDSHAKE_TIMEOUT_MS,
                )
                .await
                {
                    Ok(k) => k,
                    Err(e) => {
                        eprintln!("✗ 握手失败: {e}");
                        return;
                    }
                };
                let cancel = CancellationToken::new();
                {
                    let mut guard = active.lock().await;
                    if let Some(old) = guard.replace(cancel.clone()) {
                        old.cancel();
                    }
                }
                log("✓ 加密通道已建立");
                if let Err(e) = agent.serve_ws(ws, keys, cancel).await {
                    eprintln!("连接断开: {e}");
                }
            });
        }
    }

    async fn run_connect(self: Arc<Self>) -> Result<()> {
        let base = self
            .cfg
            .panel
            .clone()
            .ok_or_else(|| anyhow!("缺少面板地址"))?;
        let url = config::panel_ws_url(&base)?;
        let mut delay = Duration::from_secs(1);
        loop {
            log(format!("连接面板 {url} …"));
            let mut ws = match transport::connect_ws(&url, self.cfg.insecure_tls).await {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("连接失败（{e}），{}s 后重连", delay.as_secs());
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
            match protocol::client_handshake(
                &mut ws,
                &self.cfg.id,
                &self.token_bytes,
                HANDSHAKE_TIMEOUT_MS,
            )
            .await
            {
                Ok(keys) => {
                    delay = Duration::from_secs(1);
                    log("✓ 加密通道已建立");
                    let cancel = CancellationToken::new();
                    if let Err(e) = self.clone().serve_ws(ws, keys, cancel).await {
                        eprintln!("连接断开: {e}");
                    }
                }
                Err(e) => {
                    eprintln!("✗ 握手失败: {e}");
                }
            }
            log(format!("连接断开，{}s 后重连", delay.as_secs()));
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    }

    async fn serve_ws(
        self: Arc<Self>,
        mut ws: WsStream,
        keys: Keys,
        cancel: CancellationToken,
    ) -> Result<()> {
        let mut sealer = Sealer::new(&keys.k_a2p);
        let mut opener = Opener::new(&keys.k_p2a);
        let hi = json!({
            "info": system::sys_info(&self.cfg),
            "instances": self.manager.list(),
        });
        self.send_event(&mut ws, &mut sealer, "hi", hi).await?;
        let mut events_rx = self.manager.subscribe();

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = ws.close(None).await;
                    break;
                }
                maybe_event = events_rx.recv() => {
                    match maybe_event {
                        Ok(evt) => self.send_enc(&mut ws, &mut sealer, &evt).await?,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                item = ws.next() => {
                    match item {
                        Some(Ok(Message::Binary(data))) => {
                            let plain = opener.open(&data)?;
                            let value: Value = serde_json::from_slice(&plain)?;
                            self.handle_secure_message(&mut ws, &mut sealer, &value).await?;
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = ws.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(e)) => return Err(e.into()),
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_enc(&self, ws: &mut WsStream, sealer: &mut Sealer, value: &Value) -> Result<()> {
        let plain = serde_json::to_vec(value)?;
        let frame = sealer.seal(&plain);
        ws.send(Message::Binary(frame.into())).await?;
        Ok(())
    }

    async fn send_event(
        &self,
        ws: &mut WsStream,
        sealer: &mut Sealer,
        event: &str,
        data: Value,
    ) -> Result<()> {
        let msg = json!({ "t": "evt", "event": event, "data": data });
        self.send_enc(ws, sealer, &msg).await
    }

    async fn handle_secure_message(
        &self,
        ws: &mut WsStream,
        sealer: &mut Sealer,
        value: &Value,
    ) -> Result<()> {
        if value.get("t").and_then(Value::as_str) != Some("req") {
            return Ok(());
        }
        let id = value.get("id").cloned().unwrap_or(Value::Null);
        let action = value
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let resp = match self.dispatch(action, &params).await {
            Ok(result) => json!({ "t": "res", "id": id, "ok": true, "result": result }),
            Err(e) => json!({ "t": "res", "id": id, "ok": false, "error": e.to_string() }),
        };
        self.send_enc(ws, sealer, &resp).await
    }

    async fn dispatch(&self, action: &str, params: &Value) -> Result<Value> {
        let name = || -> Result<&str> {
            params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("缺少实例名"))
        };
        match action {
            "ping" => Ok(json!({ "pong": true, "ts": now_ms() })),
            "sys.info" => Ok(system::sys_info(&self.cfg)),
            "sys.stats" => Ok(system::sys_stats(&self.cfg, &self.started)),
            "instance.list" => Ok(Value::Array(self.manager.list())),
            "mc.versions" => self.manager.mc_versions().await,
            "core.catalogs" => self.manager.core_catalogs().await,
            "instance.create" => self.manager.create(params).await,
            "instance.retry-install" => self.manager.retry_install(name()?).await,
            "instance.reinstall" => self.manager.reinstall(name()?, params).await,
            "instance.start" => self.manager.start(name()?),
            "instance.stop" => {
                let force = params.get("force").and_then(Value::as_bool).unwrap_or(false);
                self.manager.stop(name()?, force)
            }
            "instance.restart" => self.manager.restart(name()?).await,
            "instance.command" => {
                let cmd = params.get("cmd").and_then(Value::as_str).unwrap_or("");
                self.manager.command(name()?, cmd)
            }
            "instance.console" => {
                let tail = params
                    .get("tail")
                    .and_then(Value::as_u64)
                    .unwrap_or(200)
                    .clamp(1, 1000) as usize;
                self.manager.console(name()?, tail)
            }
            "instance.delete" => {
                let backup_first = params
                    .get("backupFirst")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let force = params.get("force").and_then(Value::as_bool).unwrap_or(false);
                self.manager.delete(name()?, backup_first, force).await
            }
            "instance.logLine" => {
                let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                self.manager.log_line(name()?, text)
            }
            "java.install" => {
                let major = params.get("major").and_then(Value::as_u64).unwrap_or(21) as u32;
                Ok(crate::java::start_java_install(&self.manager, major))
            }
            "java.list" => Ok(crate::java::list_java()),
            "java.use" => crate::java::switch_java(
                params.get("target").and_then(Value::as_str).unwrap_or(""),
            ),
            "java.uninstall" => crate::java::uninstall_java(
                params.get("target").and_then(Value::as_str).unwrap_or(""),
            ),
            _ => bail!("未知操作: {action}"),
        }
    }
}
