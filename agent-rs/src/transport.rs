//! TCP / TLS / WebSocket transport helpers for the Rust Agent.
//!
//! The wire protocol (handshake + encrypted JSON over binary WS frames) is the
//! same as the Node Agent. This module only deals with framing/transport, so
//! `protocol.rs` can be tested against any `WebSocketStream`.

// rustls 0.23 marks the ring provider / builder() helpers deprecated in favour
// of post-quantum-capable providers. M1 intentionally sticks with the small
// pure-Rust+ring setup; switch providers later if that becomes a requirement.
#![allow(deprecated)]

use anyhow::{bail, Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};
use std::fs::File;
use std::io::BufReader;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Once};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::{accept_hdr_async, client_async};
use url::Url;

pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

pub type BoxedStream = Box<dyn AsyncStream>;
pub type WsStream = tokio_tungstenite::WebSocketStream<BoxedStream>;

static CRYPTO_INIT: Once = Once::new();

/// Install the rustls ring crypto provider exactly once before building any
/// ServerConfig/ClientConfig (rustls 0.23 requires an explicit or installed
/// process-default provider).
pub fn install_crypto_provider() {
    CRYPTO_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub fn tls_acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor> {
    install_crypto_provider();
    let cert_file = File::open(cert).with_context(|| format!("打开证书失败: {}", cert.display()))?;
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("读取证书失败")?;
    if certs.is_empty() {
        bail!("证书文件里没有可用证书: {}", cert.display());
    }
    let key_file = File::open(key).with_context(|| format!("打开私钥失败: {}", key.display()))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .context("读取私钥失败")?
        .ok_or_else(|| anyhow::anyhow!("私钥文件里没有可用私钥: {}", key.display()))?;
    let cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("TLS 证书/私钥不匹配或格式错误")?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

#[derive(Debug)]
struct NoCertificateVerification {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_connector(insecure: bool) -> Result<TlsConnector> {
    install_crypto_provider();
    let config = if insecure {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification { provider }))
            .with_no_client_auth()
    } else {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth()
    };
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn resolve_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let mut addrs = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("解析地址失败: {host}:{port}"))?;
    addrs
        .next()
        .ok_or_else(|| anyhow::anyhow!("地址无解析结果: {host}:{port}"))
}

/// Connect a plain TCP stream and optionally wrap it with TLS (SNI + system
/// WebPKI roots, or no certificate verification when `insecure` is true).
pub(crate) async fn connect_stream(
    host: &str,
    port: u16,
    tls: bool,
    insecure: bool,
) -> Result<BoxedStream> {
    let host_for_connect = host.trim_start_matches('[').trim_end_matches(']');
    let addr = if let Ok(ip) = host_for_connect.parse::<IpAddr>() {
        SocketAddr::new(ip, port)
    } else {
        resolve_addr(host_for_connect, port).await?
    };
    let tcp = TcpStream::connect(addr)
        .await
        .with_context(|| format!("连接失败: {host}:{port}"))?;
    let _ = tcp.set_nodelay(true);
    if tls {
        let connector = tls_connector(insecure)?;
        let server_name = ServerName::try_from(host_for_connect.to_string())
            .with_context(|| format!("无效的 TLS 主机名: {host_for_connect}"))?;
        let tls: TlsStream<TcpStream> = connector
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("TLS 握手失败: {host}:{port}"))?;
        Ok(Box::new(tls))
    } else {
        Ok(Box::new(tcp))
    }
}

pub async fn connect_ws(url: &Url, insecure: bool) -> Result<WsStream> {
    let host = url.host_str().ok_or_else(|| anyhow::anyhow!("地址缺少主机名"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("地址缺少端口"))?;
    let stream = match url.scheme() {
        "ws" => connect_stream(host, port, false, false).await?,
        "wss" => connect_stream(host, port, true, insecure).await?,
        _ => bail!("只支持 ws:// / wss:// 地址"),
    };
    let (ws, _res) = client_async(url.as_str(), stream)
        .await
        .context("WebSocket 客户端握手失败")?;
    Ok(ws)
}

/// Accept a WS connection and require the `/agent/ws` path, matching the
/// Node Agent's WSServer. Must be called after TLS (if any).
pub async fn accept_ws(stream: BoxedStream) -> Result<WsStream> {
    let ws = accept_hdr_async(stream, |req: &Request, resp: Response| {
        if req.uri().path() == "/agent/ws" {
            Ok(resp)
        } else {
            let mut err = ErrorResponse::default();
            *err.status_mut() = StatusCode::NOT_FOUND;
            *err.body_mut() = Some("not found".to_string());
            Err(err)
        }
    })
    .await
    .context("WebSocket 服务端握手失败")?;
    Ok(ws)
}
