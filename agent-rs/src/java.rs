//! Java runtime management (M2, Linux server target).
//!
//! Mirrors the Node Agent's managed layout:
//!   /opt/blocknexus-java/jdk-<major>...   installed Temurin JREs
//!   /usr/local/bin/java                    symlink to the active managed runtime
//! System Java (/usr/bin/java or PATH) remains usable via `java.use target:"system"`.
//! Windows keeps using the Node Agent (Rust Windows sys.info already detects Java).

#![cfg_attr(not(target_os = "linux"), allow(unused_imports, dead_code))]

use crate::http;
use crate::instance::InstanceManager;
use crate::system;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
const JAVA_ROOT: &str = "/opt/blocknexus-java";
#[cfg(target_os = "linux")]
const JAVA_LINK: &str = "/usr/local/bin/java";

fn major_from_dir_name(name: &str) -> u32 {
    let rest = name.strip_prefix("jdk").unwrap_or(name).trim_start_matches('-');
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn active_real() -> Option<PathBuf> {
    let out = std::process::Command::new("sh")
        .args(["-c", "command -v java"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if p.is_empty() {
        return None;
    }
    std::fs::canonicalize(p).ok()
}

#[cfg(target_os = "linux")]
pub fn list_java() -> Value {
    let active_real = active_real();
    let active_is_managed = active_real
        .as_ref()
        .map(|p| p.starts_with(Path::new(JAVA_ROOT)))
        .unwrap_or(false);
    let mut managed: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(JAVA_ROOT) {
        let mut dirs: Vec<(u32, String, PathBuf)> = rd
            .flatten()
            .filter_map(|ent| {
                let name = ent.file_name().to_string_lossy().to_string();
                let full = ent.path();
                if !full.join("bin/java").exists() {
                    return None;
                }
                Some((major_from_dir_name(&name), name, full))
            })
            .collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (major, name, full) in dirs {
            let active = active_real
                .as_ref()
                .and_then(|p| std::fs::canonicalize(full.join("bin/java")).ok().map(|x| &x == p))
                .unwrap_or(false);
            managed.push(json!({ "path": full, "name": name, "major": major, "active": active }));
        }
    }
    let mut system = Value::Null;
    if Path::new("/usr/bin/java").exists() {
        if let Some(info) = system::java_info_from_cmd("/usr/bin/java") {
            system = json!({
                "path": "system",
                "name": "system",
                "major": info.get("major").cloned().unwrap_or(json!(0)),
                "raw": info.get("raw").cloned().unwrap_or(json!("")),
                "active": active_real.is_some() && !active_is_managed,
            });
        }
    }
    json!({ "active": system::java_info(), "managed": managed, "system": system })
}

#[cfg(not(target_os = "linux"))]
pub fn list_java() -> Value {
    json!({ "active": system::java_info(), "managed": [], "system": null })
}

#[cfg(target_os = "linux")]
fn set_java_link(target: &Path, force_managed: bool) -> Result<()> {
    if !force_managed {
        if let Ok(meta) = std::fs::symlink_metadata(JAVA_LINK) {
            if meta.file_type().is_symlink() {
                let old = std::fs::read_link(JAVA_LINK).unwrap_or_default();
                let old_str = old.to_string_lossy();
                if !old_str.contains(JAVA_ROOT) {
                    bail!("已存在自定义 {JAVA_LINK}，未覆盖；如需使用请手动切换");
                }
            } else {
                bail!("{JAVA_LINK} 已存在且不是符号链接，未覆盖");
            }
        }
    }
    if let Some(parent) = Path::new(JAVA_LINK).parent() {
        std::fs::create_dir_all(parent).context("创建 /usr/local/bin 失败")?;
    }
    let tmp = format!("{JAVA_LINK}.bn-tmp-{}", std::process::id());
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp).context("创建 Java 符号链接失败")?;
    if let Err(e) = std::fs::rename(&tmp, JAVA_LINK) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("替换 Java 符号链接失败");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn switch_java(target: &str) -> Result<Value> {
    if target == "system" {
        if let Ok(meta) = std::fs::symlink_metadata(JAVA_LINK) {
            if meta.file_type().is_symlink() {
                let old = std::fs::read_link(JAVA_LINK).unwrap_or_default();
                if old.to_string_lossy().contains(JAVA_ROOT) {
                    std::fs::remove_file(JAVA_LINK).context("移除 Java 符号链接失败")?;
                }
            }
        }
        let after = system::java_info();
        if after.get("installed").and_then(Value::as_bool) != Some(true) {
            bail!("已切换为系统 Java，但探测不到可用的 java（系统未装 OpenJDK？）");
        }
        return Ok(json!({ "java": after }));
    }
    let full = PathBuf::from(target);
    if !full.starts_with(JAVA_ROOT) || !full.join("bin/java").exists() {
        bail!("无效的 Java 目录");
    }
    set_java_link(&full.join("bin/java"), false)?;
    let after = system::java_info();
    if after.get("installed").and_then(Value::as_bool) != Some(true) {
        bail!("切换后未探测到可用的 java");
    }
    Ok(json!({ "java": after }))
}

#[cfg(not(target_os = "linux"))]
pub fn switch_java(_target: &str) -> Result<Value> {
    bail!("Java 多版本管理当前仅支持 Linux 服务器")
}

#[cfg(target_os = "linux")]
pub fn uninstall_java(target: &str) -> Result<Value> {
    let full = PathBuf::from(target);
    let fname = full.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if !full.starts_with(JAVA_ROOT) || !fname.starts_with("jdk-") {
        bail!("只能卸载通过面板安装的 Temurin Java");
    }
    if !full.join("bin/java").exists() {
        bail!("该目录不是有效的 Java 安装");
    }
    let list = list_java();
    let managed = list
        .get("managed")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let is_active = managed
        .iter()
        .any(|j| j.get("path").and_then(Value::as_str) == Some(full.to_string_lossy().as_ref())
            && j.get("active").and_then(Value::as_bool) == Some(true));
    if is_active {
        let mut others: Vec<&Value> = managed
            .iter()
            .filter(|j| j.get("path").and_then(Value::as_str) != Some(full.to_string_lossy().as_ref()))
            .collect();
        others.sort_by_key(|j| j.get("major").and_then(Value::as_u64).unwrap_or(0));
        if let Some(fallback) = others.last() {
            if let Some(fp) = fallback.get("path").and_then(Value::as_str) {
                set_java_link(&PathBuf::from(fp).join("bin/java"), false)?;
            }
        } else if Path::new("/usr/bin/java").exists() {
            let _ = std::fs::remove_file(JAVA_LINK);
        } else {
            bail!("这是唯一可用的 Java，卸载后将无法启动任何实例；请先安装其他版本");
        }
    }
    std::fs::remove_dir_all(&full).with_context(|| format!("删除 Java 目录失败: {}", full.display()))?;
    Ok(json!({ "java": system::java_info() }))
}

#[cfg(not(target_os = "linux"))]
pub fn uninstall_java(_target: &str) -> Result<Value> {
    bail!("Java 多版本管理当前仅支持 Linux 服务器")
}

#[cfg(target_os = "linux")]
struct TempDir(PathBuf);
#[cfg(target_os = "linux")]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
async fn install_linux(mgr: &Arc<InstanceManager>, major: u32) -> Result<()> {
    let before = system::java_info();
    if before.get("installed").and_then(Value::as_bool) == Some(true)
        && before.get("major").and_then(Value::as_u64) == Some(major as u64)
    {
        return Ok(());
    }
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "aarch64",
        other => bail!("不支持的 CPU 架构: {other}"),
    };
    let url = format!(
        "https://api.adoptium.net/v3/binary/latest/{major}/ga/linux/{arch}/jre/hotspot/normal/eclipse"
    );
    let tmp_root = std::env::temp_dir().join(format!(
        "blocknexus-jre-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&tmp_root)
            .context("创建 Java 临时目录失败")?;
    }
    let _cleanup = TempDir(tmp_root.clone());
    let archive = tmp_root.join(format!("jre{major}.tar.gz"));
    let ev = mgr.events.clone();
    let mut last_pct: i64 = -1;
    mgr.emit(
        "install.progress",
        json!({ "phase": "java", "msg": format!("下载 Temurin JRE {major}…"), "pct": 0 }),
    );
    http::download_to_file(&url, &archive, Duration::from_secs(900), move |got, total| {
        if total == 0 {
            return;
        }
        let pct = ((got * 100 / total) as i64).min(100);
        if pct / 5 != last_pct / 5 || pct == 100 {
            last_pct = pct;
            let _ = ev.send(json!({
                "t": "evt", "event": "install.progress",
                "data": { "phase": "java", "msg": format!("下载 Temurin JRE {major}… {pct}%"), "pct": pct }
            }));
        }
    })
    .await?;
    std::fs::create_dir_all(JAVA_ROOT).context("创建 /opt/blocknexus-java 失败")?;
    mgr.emit(
        "install.progress",
        json!({ "phase": "java", "msg": format!("解压到 {JAVA_ROOT}…"), "pct": 100 }),
    );
    let status = tokio::process::Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(JAVA_ROOT)
        .status()
        .await
        .context("启动 tar 解压失败")?;
    if !status.success() {
        bail!("解压 Temurin JRE 失败（tar exit {:?}）", status.code());
    }
    let mut dirs: Vec<String> = std::fs::read_dir(JAVA_ROOT)
        .context("读取 JAVA_ROOT 失败")?
        .flatten()
        .filter_map(|ent| {
            let name = ent.file_name().to_string_lossy().to_string();
            (major_from_dir_name(&name) == major && ent.path().join("bin/java").exists()).then_some(name)
        })
        .collect();
    dirs.sort();
    let Some(dir) = dirs.last() else {
        bail!("解压后未找到对应主版本的 Java 目录");
    };
    let java_exe = Path::new(JAVA_ROOT).join(dir).join("bin/java");
    match set_java_link(&java_exe, false) {
        Ok(()) => mgr.emit(
            "install.progress",
            json!({ "phase": "java", "msg": format!("已将 java 链接到 {}", java_exe.display()), "pct": 100 }),
        ),
        Err(e) => mgr.emit(
            "install.progress",
            json!({ "phase": "java", "msg": e.to_string(), "pct": 100 }),
        ),
    }
    let after = system::java_info();
    if after.get("installed").and_then(Value::as_bool) != Some(true) {
        bail!("Java 安装后未探测到可用的 java");
    }
    Ok(())
}

/// Entry point for the `java.install` RPC: returns immediately and runs the
/// download/extract job in the background, emitting `install.progress` and
/// a final `java.updated` event (same shape as the Node Agent).
pub fn start_java_install(mgr: &Arc<InstanceManager>, major: u32) -> Value {
    if mgr.java_job.swap(true, Ordering::SeqCst) {
        return json!({ "ok": true, "started": true, "busy": true });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = major;
        mgr.java_job.store(false, Ordering::SeqCst);
        return json!({ "ok": false, "error": "Java 安装当前仅支持 Linux 服务器" });
    }
    #[cfg(target_os = "linux")]
    {
        let mgr = Arc::clone(mgr);
        tokio::spawn(async move {
            let major = if major == 0 { 21 } else { major };
            let res = install_linux(&mgr, major).await;
            match res {
                Ok(()) => {
                    let java = system::java_info();
                    mgr.emit(
                        "java.updated",
                        json!({ "done": true, "ok": true, "requested": major, "java": java }),
                    );
                }
                Err(e) => {
                    mgr.emit(
                        "java.updated",
                        json!({ "done": true, "ok": false, "error": format!("{e:#}") }),
                    );
                }
            }
            mgr.java_job.store(false, Ordering::SeqCst);
        });
        json!({ "ok": true, "started": true })
    }
}
