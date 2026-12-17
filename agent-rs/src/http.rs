//! Minimal async HTTP/1.1 client for core/Java downloads.
//!
//! We deliberately avoid a second TLS stack: this reuses `transport::connect_stream`
//! (rustls + WebPKI roots) and handles redirects, Content-Length and chunked
//! bodies. It sends `Accept-Encoding: identity`/`Connection: close`, so no
//! decompression or connection pooling is needed.

use crate::config::PROTOCOL_VERSION;
use crate::transport;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use url::Url;

const MAX_REDIRECTS: usize = 5;
/// Hard safety cap for a single core/Java download (normal server jars are well below this).
pub const MAX_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

struct RawResponse {
    status: u16,
    headers: HashMap<String, String>,
    reader: BufReader<transport::BoxedStream>,
}

async fn request_once(url: &Url) -> Result<RawResponse> {
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        bail!("只支持 http(s) 地址");
    }
    let host = url.host_str().context("URL 缺少主机名")?;
    let port = url.port_or_known_default().context("URL 缺少端口")?;
    let mut stream = transport::connect_stream(host, port, scheme == "https", false).await?;

    let mut target = url.path().to_string();
    if target.is_empty() {
        target.push('/');
    }
    if let Some(q) = url.query() {
        target.push('?');
        target.push_str(q);
    }
    let host_header = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    let req = format!(
        "GET {target} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: {PROTOCOL_VERSION}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    if reader.read_line(&mut status_line).await? == 0 {
        bail!("服务器没有返回响应");
    }
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("无效的 HTTP 状态行: {}", status_line.trim()))?;

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(RawResponse {
        status,
        headers,
        reader,
    })
}

async fn request_follow(url: &str) -> Result<RawResponse> {
    let mut current = Url::parse(url).with_context(|| format!("无效的地址: {url}"))?;
    for _ in 0..=MAX_REDIRECTS {
        let resp = request_once(&current).await?;
        if (300..400).contains(&resp.status) {
            let loc = resp
                .headers
                .get("location")
                .context("重定向响应缺少 Location")?;
            current = current.join(loc).context("无效的重定向地址")?;
            continue;
        }
        return Ok(resp);
    }
    bail!("重定向过多")
}

enum BodyKind {
    Length(u64),
    Chunked { remaining: u64, need_crlf: bool },
    Eof,
}

struct BodyDecoder {
    reader: BufReader<transport::BoxedStream>,
    kind: BodyKind,
    done: bool,
}

impl BodyDecoder {
    fn new(resp: RawResponse) -> Self {
        let chunked = resp
            .headers
            .get("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false);
        let kind = if chunked {
            BodyKind::Chunked {
                remaining: 0,
                need_crlf: false,
            }
        } else if let Some(len) = resp
            .headers
            .get("content-length")
            .and_then(|v| v.parse::<u64>().ok())
        {
            BodyKind::Length(len)
        } else {
            BodyKind::Eof
        };
        Self {
            reader: resp.reader,
            kind,
            done: false,
        }
    }

    async fn next_chunk(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.done {
            return Ok(0);
        }
        match &mut self.kind {
            BodyKind::Length(rem) => {
                if *rem == 0 {
                    self.done = true;
                    return Ok(0);
                }
                let want = (*rem).min(buf.len() as u64) as usize;
                let n = self.reader.read(&mut buf[..want]).await?;
                if n == 0 {
                    bail!("响应在 Content-Length 结束前中断");
                }
                *rem -= n as u64;
                if *rem == 0 {
                    self.done = true;
                }
                Ok(n)
            }
            BodyKind::Eof => {
                let n = self.reader.read(buf).await?;
                if n == 0 {
                    self.done = true;
                }
                Ok(n)
            }
            BodyKind::Chunked {
                remaining,
                need_crlf,
            } => loop {
                if *need_crlf {
                    let mut crlf = [0u8; 2];
                    self.reader.read_exact(&mut crlf).await?;
                    if &crlf != b"\r\n" {
                        bail!("chunked 响应格式错误");
                    }
                    *need_crlf = false;
                }
                if *remaining == 0 {
                    let mut line = Vec::new();
                    if self.reader.read_until(b'\n', &mut line).await? == 0 {
                        self.done = true;
                        return Ok(0);
                    }
                    let line = String::from_utf8_lossy(&line);
                    let hex = line.trim().split(';').next().unwrap_or("").trim();
                    let size = u64::from_str_radix(hex, 16)
                        .with_context(|| format!("无效的 chunk 大小: {hex}"))?;
                    if size == 0 {
                        // consume optional trailers until the final blank line
                        loop {
                            let mut l = Vec::new();
                            let n = self.reader.read_until(b'\n', &mut l).await?;
                            if n == 0 || l == b"\r\n" || l == b"\n" {
                                break;
                            }
                        }
                        self.done = true;
                        return Ok(0);
                    }
                    *remaining = size;
                }
                let want = (*remaining).min(buf.len() as u64) as usize;
                let n = self.reader.read(&mut buf[..want]).await?;
                if n == 0 {
                    bail!("chunked 响应提前结束");
                }
                *remaining -= n as u64;
                if *remaining == 0 {
                    *need_crlf = true;
                }
                return Ok(n);
            },
        }
    }
}

async fn open_ok(url: &str, timeout: Duration) -> Result<BodyDecoder> {
    let resp = tokio::time::timeout(timeout, request_follow(url))
        .await
        .map_err(|_| anyhow::anyhow!("HTTP 请求超时: {url}"))??;
    if resp.status != 200 {
        bail!("HTTP {}: {url}", resp.status);
    }
    Ok(BodyDecoder::new(resp))
}

pub async fn fetch_bytes(url: &str, max_bytes: usize, timeout: Duration) -> Result<Vec<u8>> {
    let mut decoder = open_ok(url, timeout).await?;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = decoder.next_chunk(&mut buf).await?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_bytes {
            bail!("响应过大（超过 {} 字节）", max_bytes);
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

pub async fn fetch_json(url: &str) -> Result<serde_json::Value> {
    let bytes = fetch_bytes(url, 16 * 1024 * 1024, Duration::from_secs(30)).await?;
    serde_json::from_slice(&bytes).with_context(|| format!("解析 JSON 失败: {url}"))
}

/// Download `url` to `dest` atomically-ish (caller passes a `.tmp` path if it
/// wants transactional replacement). Progress callback receives (got, total).
pub async fn download_to_file<F: FnMut(u64, u64)>(
    url: &str,
    dest: &Path,
    timeout: Duration,
    mut on_progress: F,
) -> Result<u64> {
    let mut decoder = open_ok(url, timeout).await?;
    let total = match &decoder.kind {
        BodyKind::Length(n) => *n,
        _ => 0,
    };
    if total > MAX_DOWNLOAD_BYTES {
        bail!("下载内容过大（超过 2GB 上限）");
    }
    let mut file = File::create(dest)
        .await
        .with_context(|| format!("无法创建下载文件: {}", dest.display()))?;
    let mut got = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = decoder.next_chunk(&mut buf).await?;
        if n == 0 {
            break;
        }
        got += n as u64;
        if got > MAX_DOWNLOAD_BYTES {
            let _ = tokio::fs::remove_file(dest).await;
            bail!("下载内容过大（超过 2GB 上限）");
        }
        file.write_all(&buf[..n]).await?;
        on_progress(got, total);
    }
    file.flush().await?;
    Ok(got)
}
