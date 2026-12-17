//! CLI / environment / agent.json configuration for the Rust Agent.
//!
//! Mirrors `agent/src/config.js` closely enough for existing installer output
//! (`agent.json` with listen/panel/token/id/tls) to be reused unchanged.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Kept in sync with the Node Agent version while the Rust Agent is evaluated
/// behind the existing panel. A later panel update will switch to a dedicated
/// artifact/version contract; until then reporting the same version avoids the
/// panel's JS hot-update trying to overwrite the binary.
pub const AGENT_VERSION: &str = "0.5.6";
pub const PROTOCOL_VERSION: &str = "BlockNexus/0.5.6";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub id: String,
    pub token: String,
    pub listen: Option<u16>,
    pub panel: Option<String>,
    pub tls: Option<TlsConfig>,
    pub insecure_tls: bool,
    pub dir: PathBuf,
    pub instances: PathBuf,
}

impl Config {
    pub fn is_listen(&self) -> bool {
        self.listen.is_some()
    }
}

/// Parse `--flag value`, `--flag=value` and bare boolean `--flag` in the same
/// spirit as `agent/src/config.js`'s parseArgs.
fn parse_args(args: &[String]) -> HashMap<String, Option<String>> {
    let mut out = HashMap::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with("--") {
            i += 1;
            continue;
        }
        if let Some((k, v)) = arg.split_once('=') {
            out.insert(k.to_string(), Some(v.to_string()));
            i += 1;
            continue;
        }
        let next = args.get(i + 1);
        let takes_next = match next {
            Some(v) => !v.starts_with("--"),
            None => false,
        };
        if takes_next {
            out.insert(arg.clone(), Some(next.unwrap().clone()));
            i += 2;
        } else {
            out.insert(arg.clone(), None);
            i += 1;
        }
    }
    out
}

fn env_truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn env_flag(env: &HashMap<String, String>, name: &str) -> bool {
    env.get(name).map(|v| env_truthy(v)).unwrap_or(false)
}

fn env_or(env: &HashMap<String, String>, name: &str) -> Option<String> {
    env.get(name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn json_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Load config from process args/env and `agent.json`.
pub fn load() -> Result<Config> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env: HashMap<String, String> = std::env::vars().collect();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    load_with(&args, &env, &exe_dir)
}

pub fn load_with(args: &[String], env: &HashMap<String, String>, exe_dir: &Path) -> Result<Config> {
    let cli = parse_args(args);

    let cfg_path = cli
        .get("--config")
        .and_then(|v| v.clone())
        .map(PathBuf::from)
        .or_else(|| env_or(env, "BLOCKNEXUS_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| exe_dir.join("agent.json"));
    let file_cfg: Value = match std::fs::read_to_string(&cfg_path) {
        Ok(s) => serde_json::from_str(&s)
            .with_context(|| format!("解析 {} 失败", cfg_path.display()))?,
        Err(_) => Value::Object(Default::default()),
    };

    let cli_val = |key: &str| -> Option<String> {
        cli.get(&format!("--{key}"))
            .and_then(|v| v.as_ref())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let listen_raw = cli_val("listen")
        .or_else(|| env_or(env, "BLOCKNEXUS_LISTEN"))
        .or_else(|| file_cfg.get("listen").and_then(|v| match v {
            Value::Number(n) => n.as_u64().map(|x| x.to_string()),
            Value::String(s) => Some(s.clone()),
            _ => None,
        }));
    let listen = match listen_raw {
        Some(raw) => {
            let n: i64 = raw
                .parse()
                .map_err(|_| anyhow::anyhow!("--listen 端口不合法"))?;
            if !(1..=65535).contains(&n) {
                bail!("--listen 端口不合法");
            }
            Some(n as u16)
        }
        None => None,
    };

    let panel = if listen.is_some() {
        // listen mode ignores panel, mirroring Node's loadConfig.
        None
    } else {
        cli_val("panel")
            .or_else(|| env_or(env, "BLOCKNEXUS_PANEL"))
            .or_else(|| json_str(&file_cfg, "panel"))
    };
    let token = cli_val("token")
        .or_else(|| env_or(env, "BLOCKNEXUS_TOKEN"))
        .or_else(|| json_str(&file_cfg, "token"));
    let id = cli_val("id")
        .or_else(|| env_or(env, "BLOCKNEXUS_ID"))
        .or_else(|| json_str(&file_cfg, "id"));

    let (Some(token), Some(id)) = (token, id) else {
        bail!(
            "缺少配置：需要 token / id，并给出 --listen <端口>（面板连入）或 --panel <面板地址>（Agent 连出）"
        );
    };
    if listen.is_none() && panel.is_none() {
        bail!(
            "缺少配置：需要 --token / --id，并给出 --listen <端口>（面板连入）或 --panel <面板地址>（Agent 连出）"
        );
    }

    let dir = cli_val("dir")
        .or_else(|| env_or(env, "BLOCKNEXUS_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| exe_dir.to_path_buf());
    let instances = cli_val("instances")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("instances"));

    let cert = cli_val("tls-cert")
        .or_else(|| env_or(env, "BLOCKNEXUS_TLS_CERT"))
        .or_else(|| file_cfg.pointer("/tls/cert").and_then(Value::as_str).map(str::to_string));
    let key = cli_val("tls-key")
        .or_else(|| env_or(env, "BLOCKNEXUS_TLS_KEY"))
        .or_else(|| file_cfg.pointer("/tls/key").and_then(Value::as_str).map(str::to_string));
    let tls = match (cert, key) {
        (Some(cert), Some(key)) => Some(TlsConfig {
            cert: PathBuf::from(cert),
            key: PathBuf::from(key),
        }),
        _ => None,
    };
    let insecure_tls = cli.contains_key("--insecure")
        || env_flag(env, "BLOCKNEXUS_INSECURE")
        || file_cfg.get("tlsInsecure").and_then(Value::as_bool).unwrap_or(false);

    Ok(Config {
        id,
        token,
        listen,
        panel,
        tls,
        insecure_tls,
        dir,
        instances,
    })
}

/// Equivalent of Node's `panelWsUrl(base)`: a base URL without a path gets
/// `/agent/ws` appended; a base with a path gets `/agent/ws` appended to it.
pub fn panel_ws_url(base: &str) -> Result<url::Url> {
    let mut u = url::Url::parse(base).with_context(|| format!("无效的面板地址: {base}"))?;
    if u.scheme() != "ws" && u.scheme() != "wss" {
        bail!("面板地址需以 ws:// 或 wss:// 开头");
    }
    let path = u.path();
    let prefix = if path.is_empty() || path == "/" {
        String::new()
    } else {
        path.trim_end_matches('/').to_string()
    };
    u.set_path(&format!("{prefix}/agent/ws"));
    Ok(u)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn loads_from_cli_without_agent_json() {
        let cfg = load_with(
            &args(&[
                "--listen",
                "4567",
                "--token",
                "tok",
                "--id",
                "srv_1",
                "--tls-cert",
                "c.pem",
                "--tls-key",
                "k.pem",
                "--insecure",
            ]),
            &HashMap::new(),
            Path::new("C:/no-such-dir"),
        )
        .unwrap();
        assert_eq!(cfg.listen, Some(4567));
        assert_eq!(cfg.panel, None);
        assert_eq!(cfg.id, "srv_1");
        assert_eq!(cfg.token, "tok");
        assert_eq!(cfg.tls.unwrap().cert, PathBuf::from("c.pem"));
        assert!(cfg.insecure_tls);
        assert_eq!(cfg.instances, Path::new("C:/no-such-dir/instances"));
    }

    #[test]
    fn supports_equals_syntax_and_env_fallback() {
        let mut env = HashMap::new();
        env.insert("BLOCKNEXUS_TOKEN".into(), "envtok".into());
        env.insert("BLOCKNEXUS_INSECURE".into(), "0".into());
        let cfg = load_with(
            &args(&["--panel=ws://127.0.0.1:3080", "--id=srv_2"]),
            &env,
            Path::new("."),
        )
        .unwrap();
        assert_eq!(cfg.panel.as_deref(), Some("ws://127.0.0.1:3080"));
        assert_eq!(cfg.token, "envtok");
        assert!(!cfg.insecure_tls, "INSECURE=0 must not enable insecure TLS");
    }

    #[test]
    fn rejects_bad_port_and_missing_mode() {
        let env = HashMap::new();
        assert!(load_with(
            &args(&["--listen", "70000", "--token", "t", "--id", "i"]),
            &env,
            Path::new(".")
        )
        .is_err());
        assert!(load_with(&args(&["--token", "t", "--id", "i"]), &env, Path::new(".")).is_err());
    }

    #[test]
    fn panel_url_matches_node_contract() {
        assert_eq!(
            panel_ws_url("ws://127.0.0.1:3080").unwrap().as_str(),
            "ws://127.0.0.1:3080/agent/ws"
        );
        assert_eq!(
            panel_ws_url("ws://127.0.0.1:3080/base/").unwrap().as_str(),
            "ws://127.0.0.1:3080/base/agent/ws"
        );
        assert!(panel_ws_url("http://127.0.0.1:3080").is_err());
    }
}
