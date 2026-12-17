//! InstanceManager for Rust Agent M2.
//!
//! Owns per-instance metadata, console ring buffers and Java child processes.
//! Process I/O runs on blocking threads (std::process) so the async WS/HTTP
//! runtime stays responsive; state changes are guarded by a std::sync::Mutex.
//! Events are broadcast to every active panel connection.

use crate::system;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CONSOLE_MAX_LINES: usize = 500;
const READY_TIMEOUT_SECS: u64 = 300;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn hidden_command(program: &str) -> Command {
    let c = Command::new(program);
    #[cfg(windows)]
    {
        let mut c = c;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    }
    #[cfg(not(windows))]
    {
        c
    }
}

fn meta_str(meta: &Value, key: &str, default: &str) -> String {
    meta.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| default.to_string())
}

fn read_max_players(inst_dir: &Path) -> u64 {
    let Ok(text) = fs::read_to_string(inst_dir.join("server.properties")) else {
        return 20;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("max-players=") {
            if let Ok(n) = rest.trim().parse::<u64>() {
                return n;
            }
        }
    }
    20
}

fn core_installed(inst_dir: &Path, meta: &Value) -> bool {
    let launch = meta.get("launch");
    let file = launch
        .and_then(|v| v.get("file"))
        .and_then(Value::as_str)
        .unwrap_or("server.jar");
    let kind = launch
        .and_then(|v| v.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("jar");
    let target = if kind == "argsfile" {
        launch
            .and_then(|v| v.get("argsFile"))
            .and_then(Value::as_str)
            .unwrap_or(file)
    } else {
        file
    };
    inst_dir.join(target).exists()
}

fn spark_installed(inst_dir: &Path) -> bool {
    for sub in ["mods", "plugins"] {
        let Ok(rd) = fs::read_dir(inst_dir.join(sub)) else {
            continue;
        };
        for ent in rd.flatten() {
            if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_lowercase();
            let name = name.strip_suffix(".disabled").unwrap_or(&name);
            if name.starts_with("spark") && name.ends_with(".jar") {
                return true;
            }
        }
    }
    false
}

struct ProcState {
    pid: u32,
    stdin: Option<ChildStdin>,
}

struct Record {
    meta: Value,
    proc: Option<ProcState>,
    started_at: Option<i64>,
    ready: bool,
    buf: VecDeque<Value>,
    generation: u64,
    stopping: bool,
    start_job: bool,
}

impl Record {
    fn new(meta: Value) -> Self {
        Self {
            meta,
            proc: None,
            started_at: None,
            ready: false,
            buf: VecDeque::new(),
            generation: 0,
            stopping: false,
            start_job: false,
        }
    }
}

struct State {
    map: HashMap<String, Record>,
    next_gen: u64,
}

pub struct InstanceManager {
    pub dir: PathBuf,
    state: Mutex<State>,
    pub(crate) events: broadcast::Sender<Value>,
    pub(crate) java_job: AtomicBool,
}

impl InstanceManager {
    pub fn new(dir: PathBuf, events: broadcast::Sender<Value>) -> Result<Arc<Self>> {
        fs::create_dir_all(&dir).with_context(|| format!("创建实例目录失败: {}", dir.display()))?;
        let mut map = HashMap::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let Ok(ft) = ent.file_type() else {
                    continue;
                };
                if !ft.is_dir() {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(ent.path().join("blocknexus.json")) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if !meta.is_object() {
                    continue;
                }
                let name = meta
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| ent.file_name().to_string_lossy().into_owned());
                map.insert(name, Record::new(meta));
            }
        }
        Ok(Arc::new(Self {
            dir,
            state: Mutex::new(State { map, next_gen: 0 }),
            events,
            java_job: AtomicBool::new(false),
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    pub fn emit(&self, event: &str, data: Value) {
        let _ = self.events.send(json!({ "t": "evt", "event": event, "data": data }));
    }

    fn inst_dir(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write_meta(&self, name: &str, meta: &Value) -> Result<()> {
        let dir = self.inst_dir(name);
        fs::create_dir_all(&dir)?;
        let tmp = dir.join("blocknexus.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
        fs::rename(&tmp, dir.join("blocknexus.json"))?;
        Ok(())
    }

    fn append_console_locked(rec: &mut Record, text: String) -> Value {
        let line = json!({ "ts": now_ms(), "text": text });
        rec.buf.push_back(line.clone());
        while rec.buf.len() > CONSOLE_MAX_LINES {
            rec.buf.pop_front();
        }
        line
    }

    fn push_console(&self, name: &str, text: String) {
        let line = {
            let mut st = self.state.lock().unwrap();
            let Some(rec) = st.map.get_mut(name) else {
                return;
            };
            Self::append_console_locked(rec, text.clone())
        };
        let _ = line;
        self.emit("console", json!({ "instance": name, "lines": [text] }));
    }

    fn status_of(rec: &Record, inst_dir: &Path) -> &'static str {
        if rec.proc.is_some() {
            return if rec.ready { "running" } else { "starting" };
        }
        if rec.start_job {
            return "starting";
        }
        match rec.meta.get("installState").and_then(Value::as_str) {
            Some("downloading") | Some("pending") => "downloading",
            Some("failed") => "failed",
            _ => {
                if core_installed(inst_dir, &rec.meta) {
                    "stopped"
                } else {
                    "incomplete"
                }
            }
        }
    }

    fn status_locked(&self, name: &str) -> Option<&'static str> {
        let st = self.state.lock().unwrap();
        st.map
            .get(name)
            .map(|rec| Self::status_of(rec, &self.inst_dir(name)))
    }

    fn emit_updated(&self, name: &str) {
        if let Some(status) = self.status_locked(name) {
            self.emit("instance.updated", json!({ "instance": name, "status": status }));
        }
    }

    pub fn list(&self) -> Vec<Value> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<Value> = Vec::new();
        for (name, rec) in st.map.iter() {
            let inst_dir = self.inst_dir(name);
            let meta = &rec.meta;
            let mut obj = Map::new();
            if let Value::Object(m) = meta.clone() {
                obj.extend(m);
            }
            obj.insert("name".into(), json!(name));
            for (k, default) in [
                ("version", ""),
                ("source", "vanilla"),
                ("build", ""),
                ("url", ""),
                ("note", ""),
                ("address", ""),
                ("error", ""),
            ] {
                obj.insert(k.into(), json!(meta_str(meta, k, default)));
            }
            obj.entry("port".to_string()).or_insert(json!(25565));
            obj.entry("memoryMB".to_string()).or_insert(json!(2048));
            obj.entry("motd".to_string()).or_insert(json!("A Minecraft Server"));
            obj.entry("onlineMode".to_string()).or_insert(json!(
                meta.get("onlineMode").and_then(Value::as_bool).unwrap_or(true)
            ));
            obj.entry("createdAt".to_string()).or_insert(Value::Null);
            obj.insert(
                "startedAt".into(),
                rec.started_at.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            obj.insert(
                "pid".into(),
                rec.proc.as_ref().map(|p| json!(p.pid)).unwrap_or(Value::Null),
            );
            obj.insert("maxPlayers".into(), json!(read_max_players(&inst_dir)));
            obj.entry("watchdog".to_string()).or_insert(json!({
                "autoRestart": false, "restartDelaySec": 5, "schedules": []
            }));
            obj.entry("backupSchedule".to_string())
                .or_insert(json!({ "enabled": false, "keepCount": 0, "schedules": [] }));
            obj.insert("status".into(), json!(Self::status_of(rec, &inst_dir)));
            obj.insert("sparkInstalled".into(), json!(spark_installed(&inst_dir)));
            let tracking = meta.get("tracking");
            let tp = tracking
                .and_then(|t| t.get("players"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let tc = tracking
                .and_then(|t| t.get("chat"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            obj.insert("tracking".into(), json!({ "players": tp, "chat": tc }));
            out.push(Value::Object(obj));
        }
        out.sort_by(|a, b| {
            a.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
        });
        out
    }

    pub fn start(self: &Arc<Self>, name: &str) -> Result<Value> {
        let (pid, gen, args_display) = {
            let mut st = self.state.lock().unwrap();
            let inst_dir = self.inst_dir(name);
            // Validate everything under one lock so a concurrent second start
            // cannot spawn two Java processes for the same instance.
            let rec = st.map.get(name).ok_or_else(|| anyhow!("实例不存在: {name}"))?;
            if rec.proc.is_some() {
                bail!("实例已在运行");
            }
            match rec.meta.get("installState").and_then(Value::as_str) {
                Some("downloading") => bail!("核心还在下载/安装中"),
                Some("failed") => bail!("上次安装失败，请点「重试安装」"),
                _ => {}
            }
            let launch = rec.meta.get("launch");
            let kind = launch
                .and_then(|v| v.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("jar");
            if kind == "argsfile" {
                let args_file = launch
                    .and_then(|v| v.get("argsFile"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if args_file.is_empty() || !inst_dir.join(args_file).exists() {
                    bail!("启动参数文件缺失，请重新安装核心");
                }
            } else {
                let file = launch
                    .and_then(|v| v.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or("server.jar");
                if !inst_dir.join(file).exists() {
                    bail!("{file} 不存在，请重新安装核心");
                }
            }
            let java_cmd = system::find_java()
                .ok_or_else(|| anyhow!("未检测到 Java，请先在面板「Java 环境」里安装或切换版本"))?;
            let memory = rec
                .meta
                .get("memoryMB")
                .and_then(Value::as_u64)
                .unwrap_or(2048)
                .max(512);
            let mut args: Vec<String> = vec![
                format!("-Xms{}M", memory.min(1024)),
                format!("-Xmx{}M", memory),
                "-XX:+UseG1GC".into(),
            ];
            #[cfg(windows)]
            {
                let tmp = inst_dir.join(".tmp");
                if fs::create_dir_all(&tmp).is_ok() {
                    args.push(format!("-Djava.io.tmpdir={}", tmp.display()));
                }
            }
            if kind == "argsfile" {
                let args_file = launch
                    .and_then(|v| v.get("argsFile"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                args.push("@user_jvm_args.txt".into());
                args.push(format!("@{args_file}"));
                args.push("nogui".into());
            } else {
                let file = launch
                    .and_then(|v| v.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or("server.jar");
                args.push("-jar".into());
                args.push(file.to_string());
                args.push("nogui".into());
            }

            let mut cmd = hidden_command(&java_cmd);
            cmd.args(&args)
                .current_dir(&inst_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd
                .spawn()
                .with_context(|| format!("启动 Java 失败: {java_cmd}"))?;
            let pid = child.id();
            st.next_gen += 1;
            let gen = st.next_gen;
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let args_display = args.join(" ");
            {
                let rec = st.map.get_mut(name).expect("checked above");
                rec.generation = gen;
                rec.proc = Some(ProcState { pid, stdin });
                rec.started_at = Some(now_ms());
                rec.ready = false;
                rec.stopping = false;
            }
            // Spawn reader/wait threads outside the lock's critical work below.
            let mgr = Arc::clone(self);
            let nm = name.to_string();
            if let Some(out) = stdout {
                thread::spawn(move || {
                    let reader = BufReader::new(out);
                    for line in reader.lines().map_while(|l| l.ok()) {
                        mgr.on_line(&nm, gen, line);
                    }
                });
            }
            let mgr = Arc::clone(self);
            let nm = name.to_string();
            if let Some(err) = stderr {
                thread::spawn(move || {
                    let reader = BufReader::new(err);
                    for line in reader.lines().map_while(|l| l.ok()) {
                        mgr.on_line(&nm, gen, line);
                    }
                });
            }
            let mgr = Arc::clone(self);
            let nm = name.to_string();
            thread::spawn(move || {
                let status = child.wait();
                mgr.on_process_exit(&nm, gen, status);
            });
            let mgr = Arc::clone(self);
            let nm = name.to_string();
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(READY_TIMEOUT_SECS));
                mgr.on_ready_timeout(&nm, gen);
            });
            drop(st);
            (pid, gen, args_display)
        };

        self.push_console(
            name,
            format!("[BlockNexus] 启动: java {args_display} (pid {pid})"),
        );
        let status = self.status_locked(name).unwrap_or("starting");
        self.emit(
            "instance.updated",
            json!({ "instance": name, "status": status }),
        );
        let _ = gen;
        Ok(json!({ "ok": true, "pid": pid }))
    }

    fn on_line(&self, name: &str, gen: u64, text: String) {
        let mut became_ready = false;
        {
            let mut st = self.state.lock().unwrap();
            let Some(rec) = st.map.get_mut(name) else {
                return;
            };
            if rec.generation != gen {
                return;
            }
            let ready_now = !rec.ready && text.to_ascii_lowercase().contains("done (");
            if ready_now {
                rec.ready = true;
                became_ready = true;
            }
            Self::append_console_locked(rec, text.clone());
        }
        self.emit("console", json!({ "instance": name, "lines": [text] }));
        if became_ready {
            self.push_console(name, "[BlockNexus] 服务器已就绪（启动完成）".into());
            self.emit(
                "instance.updated",
                json!({ "instance": name, "status": "running" }),
            );
        }
    }

    fn on_ready_timeout(&self, name: &str, gen: u64) {
        let changed = {
            let mut st = self.state.lock().unwrap();
            let Some(rec) = st.map.get_mut(name) else {
                return;
            };
            if rec.generation != gen || rec.proc.is_none() || rec.ready {
                return;
            }
            rec.ready = true;
            true
        };
        if changed {
            self.push_console(
                name,
                "[BlockNexus] 未检测到就绪信号，已按运行中处理".into(),
            );
            self.emit(
                "instance.updated",
                json!({ "instance": name, "status": "running" }),
            );
        }
    }

    fn on_process_exit(
        &self,
        name: &str,
        gen: u64,
        status: std::io::Result<std::process::ExitStatus>,
    ) {
        let line = {
            let mut st = self.state.lock().unwrap();
            let Some(rec) = st.map.get_mut(name) else {
                return;
            };
            if rec.generation != gen {
                return;
            }
            rec.proc = None;
            rec.ready = false;
            let was_stopping = rec.stopping;
            rec.stopping = false;
            let desc = match status {
                Ok(s) => match s.code() {
                    Some(c) => format!("code={c}"),
                    None => "signal".to_string(),
                },
                Err(e) => format!("error={e}"),
            };
            let msg = format!("[BlockNexus] 进程退出 ({desc})");
            Self::append_console_locked(rec, msg.clone());
            let _ = was_stopping;
            msg
        };
        self.emit("console", json!({ "instance": name, "lines": [line] }));
        self.emit_updated(name);
    }

    fn write_stdin_locked(rec: &mut Record, line: &str) -> Result<()> {
        let stdin = rec
            .proc
            .as_mut()
            .and_then(|p| p.stdin.as_mut())
            .ok_or_else(|| anyhow!("实例未在运行"))?;
        stdin
            .write_all(line.as_bytes())
            .context("写入实例控制台失败")?;
        stdin.flush().ok();
        Ok(())
    }

    pub fn stop(&self, name: &str, force: bool) -> Result<Value> {
        let mut st = self.state.lock().unwrap();
        let rec = st
            .map
            .get_mut(name)
            .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
        let Some(proc_state) = rec.proc.as_ref() else {
            bail!("实例未在运行");
        };
        if force {
            let pid = proc_state.pid;
            drop(st);
            kill_pid(pid, true);
            return Ok(json!({ "ok": true, "forced": true }));
        }
        rec.stopping = true;
        let _ = Self::write_stdin_locked(rec, "stop\n");
        drop(st);
        self.push_console(name, "[BlockNexus] 发送 stop 指令…".into());
        Ok(json!({ "ok": true, "stopping": true }))
    }

    pub async fn stop_and_wait(
        self: &Arc<Self>,
        name: &str,
        timeout_ms: u64,
        force: bool,
    ) -> bool {
        let pid = {
            let mut st = self.state.lock().unwrap();
            let Some(rec) = st.map.get_mut(name) else {
                return true;
            };
            let Some(proc_state) = rec.proc.as_ref() else {
                return true;
            };
            let pid = proc_state.pid;
            rec.stopping = true;
            if force {
                drop(st);
                kill_pid(pid, true);
                pid
            } else {
                let _ = Self::write_stdin_locked(rec, "stop\n");
                drop(st);
                self.push_console(name, "[BlockNexus] 发送 stop 指令…".into());
                pid
            }
        };
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            {
                let st = self.state.lock().unwrap();
                if !st.map.get(name).map(|r| r.proc.is_some()).unwrap_or(false) {
                    return true;
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !force {
            kill_pid(pid, true);
        }
        let deadline2 = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline2 {
            {
                let st = self.state.lock().unwrap();
                if !st.map.get(name).map(|r| r.proc.is_some()).unwrap_or(false) {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    pub async fn restart(self: &Arc<Self>, name: &str) -> Result<Value> {
        let running = {
            let st = self.state.lock().unwrap();
            st.map
                .get(name)
                .map(|r| r.proc.is_some())
                .unwrap_or(false)
        };
        if running && !self.stop_and_wait(name, 45000, false).await {
            bail!("停止实例超时，未能重启");
        }
        self.start(name)
    }

    pub fn command(&self, name: &str, cmd: &str) -> Result<Value> {
        if cmd.is_empty() {
            bail!("空指令");
        }
        let mut st = self.state.lock().unwrap();
        let rec = st
            .map
            .get_mut(name)
            .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
        if rec.proc.is_none() {
            bail!("实例未在运行");
        }
        Self::write_stdin_locked(rec, &format!("{cmd}\n"))?;
        Ok(json!({ "ok": true }))
    }

    pub fn console(&self, name: &str, tail: usize) -> Result<Value> {
        let st = self.state.lock().unwrap();
        let rec = st
            .map
            .get(name)
            .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
        let tail = tail.max(1);
        let lines: Vec<Value> = rec
            .buf
            .iter()
            .skip(rec.buf.len().saturating_sub(tail))
            .cloned()
            .collect();
        Ok(json!({
            "lines": lines,
            "status": Self::status_of(rec, &self.inst_dir(name)),
        }))
    }

    pub fn log_line(&self, name: &str, text: &str) -> Result<Value> {
        let exists = {
            let st = self.state.lock().unwrap();
            st.map.contains_key(name)
        };
        if !exists {
            bail!("实例不存在: {name}");
        }
        self.push_console(name, text.chars().take(500).collect());
        Ok(json!({ "ok": true }))
    }

    /// Stop every running instance gracefully (systemd stop / Ctrl-C), then
    /// force-kill anything still alive after the deadline. Mirrors the Node
    /// Agent's stopAll-on-shutdown behaviour so Java servers are not orphaned.
    pub async fn shutdown(self: &Arc<Self>) {
        let names: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.map
                .iter()
                .filter(|(_, r)| r.proc.is_some())
                .map(|(n, _)| n.clone())
                .collect()
        };
        if names.is_empty() {
            return;
        }
        for name in &names {
            let _ = self.stop(name, false);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let any_running = {
                let st = self.state.lock().unwrap();
                st.map.values().any(|r| r.proc.is_some())
            };
            if !any_running || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let remaining: Vec<u32> = {
            let st = self.state.lock().unwrap();
            st.map
                .values()
                .filter_map(|r| r.proc.as_ref().map(|p| p.pid))
                .collect()
        };
        for pid in remaining {
            kill_pid(pid, true);
        }
        if !self.state.lock().unwrap().map.values().all(|r| r.proc.is_none()) {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    pub async fn delete(
        self: &Arc<Self>,
        name: &str,
        backup_first: bool,
        force: bool,
    ) -> Result<Value> {
        if backup_first && !force {
            bail!("Rust Agent M2 暂未实现删除前备份，请先取消勾选或关闭备份后重试");
        }
        let running = {
            let st = self.state.lock().unwrap();
            match st.map.get(name) {
                Some(r) => r.proc.is_some(),
                None => bail!("实例不存在: {name}"),
            }
        };
        if running && !self.stop_and_wait(name, 30000, true).await {
            bail!("停止实例超时，删除已中止");
        }
        {
            let mut st = self.state.lock().unwrap();
            st.map.remove(name);
        }
        let dir = self.inst_dir(name);
        if dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("删除实例目录失败: {}", dir.display()))?;
        }
        self.emit("instance.updated", json!({ "instance": name, "status": "deleted" }));
        Ok(json!({ "ok": true }))
    }
}

struct CorePlan {
    url: String,
    file_name: String,
    build: Option<String>,
}

const PAPER_API: &str = "https://fill.papermc.io/v3/projects";
const PURPUR_API: &str = "https://api.purpurmc.org/v2/purpur";
const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const MANIFEST_MIRROR: &str = "https://bmclapi2.bangbang93.com/mc/game/version_manifest_v2.json";

fn valid_instance_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() || name.len() > 32 {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn version_key(s: &str) -> Vec<u64> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|seg| !seg.is_empty())
        .filter_map(|seg| seg.parse::<u64>().ok())
        .collect()
}

fn cmp_version_desc(a: &str, b: &str) -> std::cmp::Ordering {
    version_key(b).cmp(&version_key(a))
}

fn with_mirror_host(url: &str) -> Option<String> {
    let mut u = url::Url::parse(url).ok()?;
    let host = u.host_str()?;
    if matches!(
        host,
        "piston-meta.mojang.com" | "piston-data.mojang.com" | "launcher.mojang.com"
    ) {
        u.set_host(Some("bmclapi2.bangbang93.com")).ok()?;
        return Some(u.to_string());
    }
    None
}

fn core_kinds() -> Value {
    json!([
        { "id": "vanilla", "label": "原版 Vanilla", "api": true },
        { "id": "paper", "label": "Paper", "api": true },
        { "id": "purpur", "label": "Purpur", "api": true },
        { "id": "folia", "label": "Folia", "api": true },
        { "id": "fabric", "label": "Fabric", "api": true },
        { "id": "forge", "label": "Forge", "api": true },
        { "id": "neoforge", "label": "NeoForge", "api": true },
        { "id": "url", "label": "自定义 URL", "api": false },
        { "id": "upload", "label": "上传本地核心", "api": false }
    ])
}

impl InstanceManager {
    fn meta_of(&self, name: &str) -> Option<Value> {
        let st = self.state.lock().unwrap();
        st.map.get(name).map(|r| r.meta.clone())
    }

    fn update_meta<F: FnOnce(&mut Value)>(&self, name: &str, f: F) -> Result<()> {
        let meta = {
            let mut st = self.state.lock().unwrap();
            let rec = st
                .map
                .get_mut(name)
                .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
            f(&mut rec.meta);
            rec.meta.clone()
        };
        self.write_meta(name, &meta)
    }

    async fn fetch_manifest(&self) -> Result<Value> {
        let mut last_err = None;
        for url in [MANIFEST_URL, MANIFEST_MIRROR] {
            match crate::http::fetch_json(url).await {
                Ok(v) if v.get("versions").map(|x| x.is_array()).unwrap_or(false) => return Ok(v),
                Ok(_) => last_err = Some(anyhow!("版本清单格式异常: {url}")),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("版本清单获取失败")))
    }

    async fn fetch_manifest_version_json(&self, version: &str) -> Result<Value> {
        let data = self.fetch_manifest().await?;
        let listed = data
            .get("versions")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().find(|v| v.get("id").and_then(Value::as_str) == Some(version)))
            .ok_or_else(|| anyhow!("版本不存在: {version}"))?;
        let version_url = listed
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("版本清单缺少 url"))?;
        match crate::http::fetch_json(version_url).await {
            Ok(v) => Ok(v),
            Err(e) => {
                if let Some(mirrored) = with_mirror_host(version_url) {
                    crate::http::fetch_json(&mirrored).await.map_err(|_| e)
                } else {
                    Err(e)
                }
            }
        }
    }

    async fn resolve_core_plan(
        &self,
        source: &str,
        version: &str,
        build: &str,
        custom_url: &str,
    ) -> Result<CorePlan> {
        if source == "url" {
            let u = url::Url::parse(custom_url).map_err(|_| anyhow!("无效的核心下载 URL"))?;
            if u.scheme() != "http" && u.scheme() != "https" {
                bail!("无效的核心下载 URL");
            }
            return Ok(CorePlan {
                url: custom_url.to_string(),
                file_name: "server.jar".into(),
                build: None,
            });
        }
        match source {
            "paper" | "folia" => {
                let url = format!(
                    "{PAPER_API}/{source}/versions/{}/builds",
                    version
                );
                let d = crate::http::fetch_json(&url).await?;
                let builds = d
                    .get("builds")
                    .and_then(Value::as_array)
                    .or_else(|| d.as_array())
                    .cloned()
                    .unwrap_or_default();
                if builds.is_empty() {
                    bail!("{source} {version} 没有可用构建");
                }
                let pick = if build.is_empty() {
                    builds
                        .iter()
                        .max_by_key(|b| b.get("id").and_then(Value::as_u64).unwrap_or(0))
                        .unwrap()
                } else {
                    builds
                        .iter()
                        .find(|b| {
                            b.get("id")
                                .map(|id| id.as_u64().map(|n| n.to_string()).unwrap_or_else(|| id.as_str().unwrap_or("").to_string()))
                                == Some(build.to_string())
                        })
                        .ok_or_else(|| anyhow!("构建 #{build} 不存在"))?
                };
                let id = pick
                    .get("id")
                    .map(|v| v.as_u64().map(|n| n.to_string()).unwrap_or_else(|| v.as_str().unwrap_or("").to_string()))
                    .unwrap_or_default();
                let dl = pick
                    .pointer("/downloads/server:default")
                    .ok_or_else(|| anyhow!("该构建没有服务端下载"))?;
                let dl_url = dl
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("该构建没有服务端下载"))?;
                let file_name = dl
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("server.jar")
                    .to_string();
                Ok(CorePlan {
                    url: dl_url.to_string(),
                    file_name,
                    build: Some(id),
                })
            }
            "purpur" => {
                let url = format!("{PURPUR_API}/{version}");
                let d = crate::http::fetch_json(&url).await?;
                let id = if build.is_empty() {
                    d.pointer("/builds/latest")
                        .map(|v| v.as_u64().map(|n| n.to_string()).unwrap_or_else(|| v.as_str().unwrap_or("").to_string()))
                        .unwrap_or_default()
                } else {
                    build.to_string()
                };
                if id.is_empty() {
                    bail!("purpur {version} 没有可用构建");
                }
                Ok(CorePlan {
                    url: format!("{PURPUR_API}/{version}/{id}/download"),
                    file_name: format!("purpur-{version}-{id}.jar"),
                    build: Some(id),
                })
            }
            "vanilla" => {
                let vjson = self.fetch_manifest_version_json(version).await?;
                let url = vjson
                    .pointer("/downloads/server/url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("该版本没有服务端下载（可能是快照/旧版）"))?
                    .to_string();
                Ok(CorePlan {
                    url,
                    file_name: "server.jar".into(),
                    build: None,
                })
            }
            "fabric" | "forge" | "neoforge" => {
                bail!("Rust Agent M2 暂不支持安装器型核心 {source}（当前支持 vanilla/paper/purpur/folia/url/upload）")
            }
            other => bail!("未知的核心来源: {other}"),
        }
    }

    async fn core_versions_for(&self, kind: &str) -> Result<(Vec<Value>, Option<String>)> {
        match kind {
            "vanilla" => {
                let data = self.fetch_manifest().await?;
                let latest = data
                    .pointer("/latest/release")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let versions = data
                    .get("versions")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|v| v.get("type").and_then(Value::as_str) == Some("release"))
                            .take(80)
                            .filter_map(|v| v.get("id").and_then(Value::as_str).map(|id| json!({ "id": id })))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok((versions, latest))
            }
            "paper" | "folia" => {
                let d = crate::http::fetch_json(&format!("{PAPER_API}/{kind}")).await?;
                let mut list: Vec<String> = d
                    .get("versions")
                    .and_then(Value::as_object)
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                list.sort_by(|a, b| cmp_version_desc(a, b));
                let latest = list.first().cloned();
                Ok((list.into_iter().map(|id| json!({ "id": id })).collect(), latest))
            }
            "purpur" => {
                let d = crate::http::fetch_json(PURPUR_API).await?;
                let mut list: Vec<String> = d
                    .get("versions")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                list.sort_by(|a, b| cmp_version_desc(a, b));
                let latest = list.first().cloned();
                Ok((list.into_iter().map(|id| json!({ "id": id })).collect(), latest))
            }
            other => bail!("Rust Agent M2 暂不支持核心目录: {other}"),
        }
    }

    pub async fn mc_versions(&self) -> Result<Value> {
        let data = self.fetch_manifest().await?;
        let latest = data
            .pointer("/latest/release")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let versions: Vec<Value> = data
            .get("versions")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|v| v.get("type").and_then(Value::as_str) == Some("release"))
                    .take(80)
                    .map(|v| {
                        json!({
                            "id": v.get("id").and_then(Value::as_str).unwrap_or(""),
                            "releaseTime": v.get("releaseTime").and_then(Value::as_str).unwrap_or(""),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(json!({ "latest": latest, "versions": versions, "stale": false }))
    }

    pub async fn core_catalogs(&self) -> Result<Value> {
        let mut catalogs = Map::new();
        for kind in ["vanilla", "paper", "purpur", "folia", "fabric", "forge", "neoforge"] {
            match self.core_versions_for(kind).await {
                Ok((versions, latest)) => {
                    catalogs.insert(
                        kind.to_string(),
                        json!({
                            "ok": true,
                            "versions": versions,
                            "latest": latest,
                        }),
                    );
                }
                Err(e) => {
                    catalogs.insert(
                        kind.to_string(),
                        json!({ "ok": false, "error": e.to_string(), "versions": [] }),
                    );
                }
            }
        }
        Ok(json!({ "kinds": core_kinds(), "catalogs": catalogs, "stale": false }))
    }

    fn mark_install_failed(&self, name: &str, error: &str) {
        let _ = self.update_meta(name, |m| {
            if let Some(o) = m.as_object_mut() {
                o.insert("installState".into(), json!("failed"));
                o.insert("error".into(), json!(error));
            }
        });
        self.push_console(name, format!("[BlockNexus] 安装失败: {error}"));
        self.emit_updated(name);
    }

    async fn do_install(self: Arc<Self>, name: String, custom_url: Option<String>) -> Result<()> {
        let meta = self
            .meta_of(&name)
            .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
        let source = meta.get("source").and_then(Value::as_str).unwrap_or("vanilla");
        let version = meta.get("version").and_then(Value::as_str).unwrap_or("");
        let build = meta.get("build").and_then(Value::as_str).unwrap_or("");
        let plan = if let Some(u) = custom_url.as_deref() {
            CorePlan {
                url: u.to_string(),
                file_name: "server.jar".into(),
                build: None,
            }
        } else if source == "url" {
            self.resolve_core_plan(source, version, build, meta.get("url").and_then(Value::as_str).unwrap_or(""))
                .await?
        } else {
            self.resolve_core_plan(source, version, build, "").await?
        };
        let dir = self.inst_dir(&name);
        let tmp = dir.join(if plan.file_name == "server.jar" {
            "server.jar.tmp".to_string()
        } else {
            format!("{}.tmp", plan.file_name)
        });
        let _ = fs::remove_file(&tmp);
        let ev = self.events.clone();
        let inst_name = name.clone();
        let mut last_pct: i64 = -1;
        let _ = ev.send(json!({
            "t": "evt", "event": "install.progress",
            "data": { "instance": inst_name, "phase": "download", "pct": 0 }
        }));
        let download = crate::http::download_to_file(
            &plan.url,
            &tmp,
            Duration::from_secs(900),
            move |got, total| {
                if total == 0 {
                    return;
                }
                let pct = ((got * 100 / total) as i64).min(100);
                if pct / 5 != last_pct / 5 {
                    last_pct = pct;
                    let _ = ev.send(json!({
                        "t": "evt", "event": "install.progress",
                        "data": { "instance": inst_name, "phase": "download", "pct": pct }
                    }));
                }
            },
        )
        .await;
        if let Err(e) = download {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        let final_path = dir.join("server.jar");
        if let Err(e) = tokio::fs::rename(&tmp, &final_path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(anyhow!("重命名核心文件失败: {e}"));
        }
        self.update_meta(&name, |m| {
            if let Some(o) = m.as_object_mut() {
                o.insert("launch".into(), json!({ "kind": "jar", "file": "server.jar" }));
                o.insert("installState".into(), json!("ready"));
                if let Some(b) = &plan.build {
                    o.insert("build".into(), json!(b));
                }
                o.remove("error");
            }
        })?;
        self.push_console(
            &name,
            format!("[BlockNexus] server.jar ({version}) 下载完成，可以启动了"),
        );
        self.emit_updated(&name);
        Ok(())
    }

    pub fn start_install(
        self: &Arc<Self>,
        name: &str,
        custom_url: Option<String>,
    ) -> Result<Value> {
        {
            let mut st = self.state.lock().unwrap();
            let rec = st
                .map
                .get_mut(name)
                .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
            if rec.proc.is_some() {
                bail!("实例正在运行，请先停止");
            }
            if rec.meta.get("installState").and_then(Value::as_str) == Some("downloading") {
                bail!("正在安装中");
            }
            if rec.meta.get("source").and_then(Value::as_str) == Some("upload") {
                bail!("上传型核心无需重试，请在文件管理里上传 server.jar");
            }
            if let Some(o) = rec.meta.as_object_mut() {
                o.insert("installState".into(), json!("downloading"));
                o.remove("error");
            }
        }
        let meta = self.meta_of(name).unwrap_or(Value::Null);
        self.write_meta(name, &meta)?;
        self.emit_updated(name);
        let mgr = Arc::clone(self);
        let nm = name.to_string();
        tokio::spawn(async move {
            if let Err(e) = mgr.clone().do_install(nm.clone(), custom_url).await {
                eprintln!("核心安装失败 {nm}: {e:#}");
                mgr.mark_install_failed(&nm, &format!("{e:#}"));
            }
        });
        Ok(json!({ "ok": true, "download": "started" }))
    }

    pub async fn create(self: &Arc<Self>, params: &Value) -> Result<Value> {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        if !valid_instance_name(name) {
            bail!("实例名只允许字母数字-_（1-32位）");
        }
        let dir = self.inst_dir(name);
        if self.state.lock().unwrap().map.contains_key(name) || dir.exists() {
            bail!("实例已存在");
        }
        let port = params.get("port").and_then(Value::as_u64).unwrap_or(25565);
        if !(1024..=65535).contains(&port) {
            bail!("端口需在 1024-65535");
        }
        let memory = params
            .get("memoryMB")
            .and_then(Value::as_u64)
            .unwrap_or(2048)
            .clamp(512, 32768);
        let raw_source = params.get("source").and_then(Value::as_str).unwrap_or("vanilla");
        let source = if raw_source == "mojang" { "vanilla" } else { raw_source };
        let known = [
            "vanilla", "paper", "purpur", "folia", "fabric", "forge", "neoforge", "url", "upload",
        ];
        if !known.contains(&source) {
            bail!("未知的核心来源: {source}");
        }
        let mut version = params
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let build = params
            .get("build")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut custom_url = String::new();
        if source == "url" {
            custom_url = params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let u = url::Url::parse(&custom_url).map_err(|_| anyhow!("无效的核心下载 URL"))?;
            if u.scheme() != "http" && u.scheme() != "https" {
                bail!("无效的核心下载 URL");
            }
            if version.is_empty() {
                version = format!("custom-{}", u.host_str().unwrap_or("url"));
            }
        } else if source == "upload" && version.is_empty() {
            version = "custom".into();
        }
        if version.is_empty() {
            bail!("缺少版本号");
        }
        if params.get("eula").and_then(Value::as_bool) != Some(true) {
            bail!("需要同意 Minecraft EULA");
        }
        let motd = params.get("motd").and_then(Value::as_str).unwrap_or("A Minecraft Server");
        let motd: String = motd.chars().take(100).collect();
        let online_mode = params.get("onlineMode").and_then(Value::as_bool).unwrap_or(true);
        let meta = json!({
            "name": name,
            "version": version,
            "source": source,
            "build": build,
            "url": custom_url,
            "port": port,
            "memoryMB": memory,
            "motd": motd,
            "onlineMode": online_mode,
            "note": "",
            "address": "",
            "watchdog": { "autoRestart": false, "restartDelaySec": 5, "schedules": [] },
            "eula": true,
            // start_install immediately flips this to downloading (and guards
            // concurrent retries); "pending" avoids tripping that guard here.
            "installState": "pending",
            "createdAt": now_ms(),
        });
        fs::create_dir_all(&dir)?;
        {
            let mut st = self.state.lock().unwrap();
            st.map.insert(name.to_string(), Record::new(meta.clone()));
        }
        self.write_meta(name, &meta)?;
        fs::write(
            dir.join("eula.txt"),
            "# accepted via BlockNexus panel\neula=true\n",
        )?;
        fs::write(
            dir.join("server.properties"),
            format!(
                "server-port={port}\nmotd={}\nmax-players=20\nonline-mode={online_mode}\nview-distance=10\nspawn-protection=8\n\n",
                meta["motd"].as_str().unwrap_or("A Minecraft Server")
            ),
        )?;
        self.emit_updated(name);
        if source == "upload" {
            self.update_meta(name, |m| {
                if let Some(o) = m.as_object_mut() {
                    o.insert("installState".into(), json!("ready"));
                    o.insert("launch".into(), json!({ "kind": "jar", "file": "server.jar" }));
                }
            })?;
            self.push_console(
                name,
                "[BlockNexus] 实例已创建，等待上传 server.jar（可在创建向导或文件管理中上传）"
                    .into(),
            );
            self.emit_updated(name);
            return Ok(json!({ "ok": true, "source": "upload" }));
        }
        let custom = if source == "url" && !custom_url.is_empty() {
            Some(custom_url)
        } else {
            None
        };
        // start_install sets installState downloading again; it spawns the background task.
        self.start_install(name, custom)?;
        Ok(json!({ "ok": true, "download": "started" }))
    }

    pub async fn retry_install(self: &Arc<Self>, name: &str) -> Result<Value> {
        let custom = {
            let st = self.state.lock().unwrap();
            let rec = st
                .map
                .get(name)
                .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
            let source = rec.meta.get("source").and_then(Value::as_str).unwrap_or("vanilla");
            if source == "url" {
                rec.meta.get("url").and_then(Value::as_str).map(str::to_string)
            } else {
                None
            }
        };
        self.start_install(name, custom)
    }

    pub async fn reinstall(self: &Arc<Self>, name: &str, opts: &Value) -> Result<Value> {
        {
            let mut st = self.state.lock().unwrap();
            let rec = st
                .map
                .get_mut(name)
                .ok_or_else(|| anyhow!("实例不存在: {name}"))?;
            if rec.proc.is_some() {
                bail!("实例正在运行，请先停止");
            }
            if rec.meta.get("installState").and_then(Value::as_str) == Some("downloading") {
                bail!("正在安装中");
            }
            let known = [
                "vanilla", "paper", "purpur", "folia", "fabric", "forge", "neoforge", "url", "upload",
            ];
            if let Some(o) = rec.meta.as_object_mut() {
                if let Some(s) = opts.get("source").and_then(Value::as_str) {
                    if known.contains(&s) {
                        o.insert("source".into(), json!(s));
                    }
                }
                if let Some(v) = opts.get("version").and_then(Value::as_str) {
                    o.insert("version".into(), json!(v));
                }
                if let Some(v) = opts.get("build").and_then(Value::as_str) {
                    o.insert("build".into(), json!(v));
                }
                if let Some(v) = opts.get("url").and_then(Value::as_str) {
                    o.insert("url".into(), json!(v));
                }
                o.remove("launch");
            }
        }
        let dir = self.inst_dir(name);
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let fname = ent.file_name().to_string_lossy().to_string();
                let is_installer = {
                    let l = fname.to_ascii_lowercase();
                    (l.starts_with("forge") || l.starts_with("neoforge") || l.starts_with("fabric"))
                        && (l.contains("installer"))
                        && (l.ends_with(".jar") || l.ends_with(".log"))
                };
                if matches!(
                    fname.as_str(),
                    "server.jar" | "server.jar.tmp" | "fabric-server-launch.jar" | "libraries" | "versions"
                ) || is_installer
                {
                    let _ = if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        fs::remove_dir_all(ent.path())
                    } else {
                        fs::remove_file(ent.path())
                    };
                }
            }
        }
        let meta = self.meta_of(name).unwrap_or(Value::Null);
        self.write_meta(name, &meta)?;
        let custom = if meta.get("source").and_then(Value::as_str) == Some("url") {
            meta.get("url").and_then(Value::as_str).map(str::to_string)
        } else {
            None
        };
        self.push_console(name, "[BlockNexus] 重装核心".into());
        self.start_install(name, custom)
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32, force: bool) {
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    unsafe {
        libc::kill(pid as i32, sig);
    }
}

#[cfg(not(unix))]
fn kill_pid(pid: u32, force: bool) {
    let _ = force;
    #[cfg(windows)]
    {
        let mut c = hidden_command("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        let _ = c.status();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "blocknexus-rs-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn list_computes_defaults_and_status() {
        let root = temp_root("instlist");
        let instances = root.join("instances");
        let inst = instances.join("demo");
        fs::create_dir_all(&inst).unwrap();
        fs::write(
            inst.join("blocknexus.json"),
            r#"{"name":"demo","version":"1.21.1","source":"vanilla","port":25565,"memoryMB":512,"installState":"ready","launch":{"kind":"jar","file":"server.jar"}}"#,
        )
        .unwrap();
        fs::write(inst.join("server.properties"), "max-players=30\n").unwrap();
        let (tx, _rx) = broadcast::channel(32);
        let mgr = InstanceManager::new(instances.clone(), tx).unwrap();

        let before = mgr.list();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0]["status"], "incomplete");
        assert_eq!(before[0]["source"], "vanilla");
        assert_eq!(before[0]["build"], "");
        assert_eq!(before[0]["maxPlayers"], 30);
        assert_eq!(before[0]["onlineMode"], true);
        assert_eq!(before[0]["tracking"]["players"], true);
        assert_eq!(before[0]["sparkInstalled"], false);
        assert_eq!(before[0]["pid"], Value::Null);

        fs::write(inst.join("server.jar"), b"jar").unwrap();
        let after = mgr.list();
        assert_eq!(after[0]["status"], "stopped");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn version_and_name_helpers() {
        assert!(valid_instance_name("Survival_1-a"));
        assert!(!valid_instance_name(""));
        assert!(!valid_instance_name("-bad"));
        assert!(!valid_instance_name("a b"));
        assert_eq!(cmp_version_desc("1.21.4", "1.21.3"), std::cmp::Ordering::Less);
        assert_eq!(cmp_version_desc("1.21", "1.21.1"), std::cmp::Ordering::Greater);
    }

    /// Network test: run with `cargo test -- --ignored online_core_resolvers`.
    #[tokio::test]
    #[ignore = "requires internet access"]
    async fn online_core_resolvers() {
        let root = temp_root("resolve");
        let (tx, _rx) = broadcast::channel(32);
        let mgr = InstanceManager::new(root.join("instances"), tx).unwrap();
        let paper = mgr
            .resolve_core_plan("paper", "1.21.8", "", "")
            .await
            .unwrap();
        assert!(paper.url.contains("paper-1.21.8"), "{}", paper.url);
        assert_eq!(paper.build.as_deref(), Some("60"));
        let vanilla = mgr
            .resolve_core_plan("vanilla", "1.20.1", "", "")
            .await
            .unwrap();
        assert!(vanilla.url.contains("piston-data.mojang.com") || vanilla.url.contains("bmclapi"), "{}", vanilla.url);
        let _ = fs::remove_dir_all(&root);
    }
}
