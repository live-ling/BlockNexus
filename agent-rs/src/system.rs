//! System information and read-only instance metadata for the M1 Rust Agent.
//!
//! Linux is the production target for this crate; the non-Linux paths keep the
//! binary compiling and return safe empty values so protocol tests can run on
//! a Windows developer machine. Windows local-server Agent support stays on
//! the existing Node Agent for now.

use crate::config::{Config, AGENT_VERSION};
use serde_json::{json, Value};
#[cfg(target_os = "linux")]
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static CPU_STATE: OnceLock<Mutex<Option<(u64, u64)>>> = OnceLock::new();

fn cpu_state() -> &'static Mutex<Option<(u64, u64)>> {
    CPU_STATE.get_or_init(|| Mutex::new(None))
}

fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

fn hostname() -> String {
    hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn java_command_name() -> &'static str {
    "java"
}

#[cfg(windows)]
fn command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new(program);
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    c
}

#[cfg(not(windows))]
fn command(program: &str) -> Command {
    Command::new(program)
}

pub fn java_info_from_cmd(cmd: &str) -> Option<Value> {
    let out = command(cmd).arg("-version").output().ok()?;
    let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stdout));
    let pos = text.find("version \"")?;
    let rest = &text[pos + "version \"".len()..];
    let end = rest.find('"').unwrap_or(rest.len());
    let ver = &rest[..end];
    let parts: Vec<&str> = ver.split('.').collect();
    let first: u32 = parts.first()?.parse().ok()?;
    let major = if first == 1 {
        parts.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0)
    } else {
        first
    };
    if major == 0 {
        return None;
    }
    let raw = text.lines().next().unwrap_or("").trim().to_string();
    Some(json!({ "installed": true, "major": major, "raw": raw }))
}

/// Return a Java executable that responds to `-version` (same fallback order
/// as the Node Agent on Linux: PATH first, then /usr/local/bin).
pub fn find_java() -> Option<String> {
    if java_info_from_cmd(java_command_name()).is_some() {
        return Some(java_command_name().to_string());
    }
    #[cfg(target_os = "linux")]
    {
        if java_info_from_cmd("/usr/local/bin/java").is_some() {
            return Some("/usr/local/bin/java".to_string());
        }
    }
    None
}

pub fn java_info() -> Value {
    match find_java() {
        Some(cmd) => java_info_from_cmd(&cmd).unwrap_or_else(|| json!({ "installed": false })),
        None => json!({ "installed": false }),
    }
}

#[cfg(target_os = "linux")]
fn read_cpu_times() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3];
    let total: u64 = vals.iter().sum();
    Some((total, idle))
}

#[cfg(not(target_os = "linux"))]
fn read_cpu_times() -> Option<(u64, u64)> {
    None
}

/// Establish the first /proc/stat sample at process startup so the first
/// `sys.stats` call reports a useful average instead of null (Node's module
/// load does the same).
pub fn prime_cpu() {
    if let Some(now) = read_cpu_times() {
        if let Ok(mut guard) = cpu_state().lock() {
            *guard = Some(now);
        }
    }
}

fn cpu_pct() -> Option<u32> {
    let now = read_cpu_times()?;
    let mut guard = cpu_state().lock().ok()?;
    let prev = guard.replace(now)?;
    let d_total = now.0.saturating_sub(prev.0);
    let d_idle = now.1.saturating_sub(prev.1);
    if d_total == 0 {
        return None;
    }
    let pct = (1.0 - d_idle as f64 / d_total as f64) * 100.0;
    Some(pct.clamp(0.0, 100.0).round() as u32)
}

#[cfg(target_os = "linux")]
fn read_meminfo() -> (u64, u64) {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let field = |needle: &str| -> Option<u64> {
        text.lines().find_map(|line| {
            let (k, rest) = line.split_once(':')?;
            if k.trim() != needle {
                return None;
            }
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
    };
    let total_kb = field("MemTotal").unwrap_or(0);
    let avail_kb = field("MemAvailable")
        .or_else(|| field("MemFree"))
        .unwrap_or(0);
    (total_kb, avail_kb)
}

#[cfg(target_os = "linux")]
fn linux_os_info() -> (String, Value, String) {
    let release = fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_string();
    let os = if release.is_empty() {
        "Linux".to_string()
    } else {
        format!("Linux {release}")
    };

    let mut id = String::new();
    let mut name = String::new();
    let mut pretty = String::new();
    if let Ok(text) = fs::read_to_string("/etc/os-release") {
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            match k.trim() {
                "ID" => id = val,
                "NAME" => name = val,
                "PRETTY_NAME" => pretty = val,
                _ => {}
            }
        }
    }
    let distro = if id.is_empty() && pretty.is_empty() && name.is_empty() {
        json!({ "id": "linux", "name": format!("Linux {release}").trim() })
    } else {
        json!({
            "id": id.to_lowercase(),
            "name": if !pretty.is_empty() { pretty } else if !name.is_empty() { name } else { id }
        })
    };

    let mut cpu_model = String::new();
    if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim() == "model name" && !v.trim().is_empty() {
                    cpu_model = v.trim().to_string();
                    break;
                }
            }
        }
    }
    (os, distro, cpu_model)
}

#[cfg(not(target_os = "linux"))]
fn linux_os_info() -> (String, Value, String) {
    let os = if cfg!(windows) {
        "Windows_NT".to_string()
    } else if cfg!(target_os = "macos") {
        "Darwin".to_string()
    } else {
        std::env::consts::OS.to_string()
    };
    let distro = if cfg!(windows) {
        json!({ "id": "windows", "name": "Windows" })
    } else if cfg!(target_os = "macos") {
        json!({ "id": "macos", "name": "macOS" })
    } else {
        json!({ "id": std::env::consts::OS, "name": std::env::consts::OS })
    };
    let cpu = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default();
    (os, distro, cpu)
}

pub fn sys_info(cfg: &Config) -> Value {
    let (os, distro, cpu_model) = linux_os_info();
    let mem_total_mb = {
        #[cfg(target_os = "linux")]
        {
            let (total_kb, _) = read_meminfo();
            ((total_kb as f64) / 1024.0).round() as u64
        }
        #[cfg(not(target_os = "linux"))]
        {
            0u64
        }
    };
    json!({
        "hostname": hostname(),
        "os": os,
        "arch": arch_name(),
        "distro": distro,
        "cpuModel": cpu_model,
        "node": format!("Rust {}", env!("CARGO_PKG_VERSION")),
        "runtime": "rust",
        "agentVersion": AGENT_VERSION,
        "memTotalMB": mem_total_mb,
        "dir": cfg.dir.to_string_lossy(),
        "instancesDir": cfg.instances.to_string_lossy(),
        "java": java_info(),
    })
}

#[cfg(target_os = "linux")]
fn self_rss_mb() -> u64 {
    let Ok(statm) = fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    ((pages.saturating_mul(page_size)) as f64 / 1_048_576.0).round() as u64
}

#[cfg(not(target_os = "linux"))]
fn self_rss_mb() -> u64 {
    0
}

#[cfg(unix)]
fn disk_stats(path: &Path) -> Option<(f64, f64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let total = (st.f_blocks as u128) * (st.f_frsize as u128);
    let free = (st.f_bavail as u128) * (st.f_frsize as u128);
    let gb = |n: u128| ((n as f64 / 1_073_741_824.0) * 10.0).round() / 10.0;
    Some((gb(total), gb(free)))
}

#[cfg(not(unix))]
fn disk_stats(_path: &Path) -> Option<(f64, f64)> {
    None
}

pub fn sys_stats(cfg: &Config, started: &Instant) -> Value {
    let (mem_total_mb, mem_used_mb) = {
        #[cfg(target_os = "linux")]
        {
            let (total_kb, avail_kb) = read_meminfo();
            let total_mb = ((total_kb as f64) / 1024.0).round() as u64;
            let used_kb = total_kb.saturating_sub(avail_kb);
            let used_mb = ((used_kb as f64) / 1024.0).round() as u64;
            (total_mb, used_mb)
        }
        #[cfg(not(target_os = "linux"))]
        {
            (0u64, 0u64)
        }
    };
    let disk = disk_stats(&cfg.instances).map(|(total, free)| json!({
        "totalGB": total, "freeGB": free
    }));
    let rss = self_rss_mb();
    json!({
        "memTotalMB": mem_total_mb,
        "memUsedMB": mem_used_mb,
        "cpuPct": match cpu_pct() { Some(v) => json!(v), None => Value::Null },
        "disk": disk.unwrap_or(Value::Null),
        "self": {
            "rssMB": rss,
            "heapUsedMB": rss,
            "uptimeSec": started.elapsed().as_secs(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sys_info_has_panel_contract_fields() {
        let cfg = Config {
            id: "srv_x".into(),
            token: "tok".into(),
            listen: Some(12345),
            panel: None,
            tls: None,
            insecure_tls: false,
            dir: std::env::temp_dir(),
            instances: std::env::temp_dir().join("instances"),
        };
        let v = sys_info(&cfg);
        for key in [
            "hostname",
            "os",
            "arch",
            "distro",
            "cpuModel",
            "node",
            "agentVersion",
            "memTotalMB",
            "dir",
            "instancesDir",
            "java",
        ] {
            assert!(v.get(key).is_some(), "sys.info missing {key}");
        }
        assert_eq!(v["agentVersion"], AGENT_VERSION);
        assert!(v["java"].is_object());
        assert_eq!(v["runtime"], "rust");
    }
}
