//! Capability-isolated HTTP/HTTPS networking layer with single-resolve SSRF
//! DNS pinning, audited pure-Rust TLS (rustls + RustCrypto), HTTP CONNECT
//! proxy support, and strict request/byte/redirect/timeout enforcement.

use base64::Engine as _;
use bytes::Bytes;
use flate2::read::{DeflateDecoder, GzDecoder};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

pub const DEFAULT_USER_AGENT: &str = "VitnaBrowser/0.1 (+https://vitna.ai)";

#[derive(Debug, Error)]
pub enum NetError {
    #[error("destination_blocked: {0}")]
    DestinationBlocked(String),
    #[error("request_limit")]
    RequestLimit,
    #[error("transfer_limit")]
    TransferLimit,
    #[error("target_timeout")]
    Timeout,
    #[error("navigation_blocked: {0}")]
    NavigationBlocked(String),
    #[error("target_unreachable: {0}")]
    Unreachable(String),
    #[error("proxy_unavailable: {0}")]
    ProxyUnavailable(String),
    #[error("page_too_large")]
    ResponseTooLarge,
}

impl NetError {
    pub fn code(&self) -> &'static str {
        match self {
            NetError::DestinationBlocked(_) => "destination_blocked",
            NetError::RequestLimit => "request_limit",
            NetError::TransferLimit => "transfer_limit",
            NetError::Timeout => "target_timeout",
            NetError::NavigationBlocked(_) => "navigation_blocked",
            NetError::Unreachable(_) => "target_unreachable",
            NetError::ProxyUnavailable(_) => "proxy_unavailable",
            NetError::ResponseTooLarge => "page_too_large",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NetPolicy {
    pub max_requests: usize,
    pub max_bytes: u64,
    pub max_response_bytes: usize,
    pub max_redirects: usize,
    pub timeout_ms: u64,
    pub allowed_hosts: Vec<String>,
    pub blocked_hosts: Vec<String>,
    pub allow_http: bool,
    pub allow_loopback: bool,
    pub proxy_url: Option<Url>,
    pub user_agent: String,
    pub extra_headers: HashMap<String, String>,
}

impl Default for NetPolicy {
    fn default() -> Self {
        Self {
            max_requests: 80,
            max_bytes: 20 * 1024 * 1024,
            max_response_bytes: 2 * 1024 * 1024,
            max_redirects: 8,
            timeout_ms: 30_000,
            allowed_hosts: Vec::new(),
            blocked_hosts: Vec::new(),
            allow_http: false,
            allow_loopback: false,
            proxy_url: None,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            extra_headers: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkReceipt {
    pub requests: usize,
    #[serde(rename = "blockedRequests")]
    pub blocked_requests: usize,
    #[serde(rename = "transferredBytes")]
    pub transferred_bytes: u64,
    #[serde(rename = "connectionFailures")]
    pub connection_failures: usize,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub url: Url,
    pub final_url: Url,
    pub status: u16,
    pub content_type: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

/// Checks whether an IP address is globally routable public address space.
/// Refuses loopback, RFC1918, link-local (including cloud metadata 169.254.169.254),
/// CGNAT, multicast, broadcast, documentation, ULA, and IPv4-mapped private IPv6.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_v4(mapped);
            }
            let segs = v6.segments();
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            // Unique local fc00::/7
            if (segs[0] & 0xfe00) == 0xfc00 {
                return false;
            }
            // Link-local fe80::/10
            if (segs[0] & 0xffc0) == 0xfe80 {
                return false;
            }
            // Documentation 2001:db8::/32
            if segs[0] == 0x2001 && segs[1] == 0x0db8 {
                return false;
            }
            // Site-local deprecated fec0::/10
            if (segs[0] & 0xffc0) == 0xfec0 {
                return false;
            }
            // NAT64 well-known prefix 64:ff9b::/96 -> check embedded IPv4
            if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
                let embedded = Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                return is_public_v4(embedded);
            }
            true
        }
    }
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    if v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_multicast()
        || v4.is_unspecified()
    {
        return false;
    }
    // 0.0.0.0/8
    if o[0] == 0 {
        return false;
    }
    // CGNAT 100.64.0.0/10
    if o[0] == 100 && (o[1] & 0xc0) == 64 {
        return false;
    }
    // Benchmarking 198.18.0.0/15
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    // Reserved 240.0.0.0/4
    if o[0] >= 240 {
        return false;
    }
    true
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    let h = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(&h);
    matches!(h, "localhost" | "127.0.0.1" | "::1")
        || h.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

pub fn validate_target_url(raw: &str, policy: &NetPolicy) -> Result<Url, NetError> {
    if raw.is_empty() || raw.len() > 4096 || raw.chars().any(|c| c.is_control()) {
        return Err(NetError::DestinationBlocked("malformed URL".into()));
    }
    let mut url = Url::parse(raw)
        .map_err(|e| NetError::DestinationBlocked(format!("invalid URL: {e}")))?;
    url.set_fragment(None);

    let scheme = url.scheme();
    if scheme != "https" && !(scheme == "http" && (policy.allow_http || policy.allow_loopback)) {
        return Err(NetError::DestinationBlocked(format!(
            "scheme '{scheme}' not allowed"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(NetError::DestinationBlocked("URL credentials refused".into()));
    }

    let host = url
        .host_str()
        .ok_or_else(|| NetError::DestinationBlocked("missing host".into()))?
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if host.is_empty() {
        return Err(NetError::DestinationBlocked("empty host".into()));
    }

    let loopback = is_loopback_host(&host);
    if loopback {
        if !policy.allow_loopback {
            return Err(NetError::DestinationBlocked("loopback host refused".into()));
        }
    } else {
        if scheme == "http" && !policy.allow_http {
            return Err(NetError::DestinationBlocked("plain HTTP refused".into()));
        }
        if let Some(port) = url.port() {
            if port != 443 && !(scheme == "http" && port == 80) {
                return Err(NetError::DestinationBlocked(format!(
                    "non-standard port {port} refused"
                )));
            }
        }
        let unbracketed = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host);
        if let Ok(ip) = unbracketed.parse::<IpAddr>() {
            if !is_public_ip(ip) {
                return Err(NetError::DestinationBlocked("private IP refused".into()));
            }
        } else if host == "localhost"
            || host.ends_with(".localhost")
            || host.ends_with(".local")
            || host.ends_with(".internal")
            || !host.contains('.')
        {
            return Err(NetError::DestinationBlocked("internal hostname refused".into()));
        }
    }

    if !policy.allowed_hosts.is_empty() {
        let allowed = policy.allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host));
        if !allowed {
            return Err(NetError::DestinationBlocked(format!(
                "host '{host}' outside allowed_hosts"
            )));
        }
    }

    if policy.blocked_hosts.iter().any(|b| {
        let b = b.to_ascii_lowercase();
        host == b || host.ends_with(&format!(".{b}"))
    }) {
        return Err(NetError::DestinationBlocked(format!(
            "host '{host}' is blocked"
        )));
    }

    Ok(url)
}

pub struct GuardedNetClient {
    policy: NetPolicy,
    tls_config: Arc<ClientConfig>,
    requests: AtomicUsize,
    blocked_requests: AtomicUsize,
    transferred_bytes: AtomicU64,
    connection_failures: AtomicUsize,
}

static SHARED_TLS_CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();

fn shared_tls_config() -> Result<Arc<ClientConfig>, NetError> {
    let cached = SHARED_TLS_CONFIG.get_or_init(|| {
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls_rustcrypto::provider());
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("tls config failed: {e}"))
            .map(|b| Arc::new(b.with_root_certificates(root_store).with_no_client_auth()))
    });
    cached
        .as_ref()
        .map(Arc::clone)
        .map_err(|e| NetError::Unreachable(e.clone()))
}

impl GuardedNetClient {
    pub fn new(policy: NetPolicy) -> Result<Self, NetError> {
        let tls_config = shared_tls_config()?;
        Ok(Self {
            policy,
            tls_config,
            requests: AtomicUsize::new(0),
            blocked_requests: AtomicUsize::new(0),
            transferred_bytes: AtomicU64::new(0),
            connection_failures: AtomicUsize::new(0),
        })
    }

    pub fn policy(&self) -> &NetPolicy {
        &self.policy
    }

    pub fn receipt(&self) -> NetworkReceipt {
        NetworkReceipt {
            requests: self.requests.load(Ordering::Relaxed),
            blocked_requests: self.blocked_requests.load(Ordering::Relaxed),
            transferred_bytes: self.transferred_bytes.load(Ordering::Relaxed),
            connection_failures: self.connection_failures.load(Ordering::Relaxed),
        }
    }

    pub fn record_blocked(&self) {
        self.blocked_requests.fetch_add(1, Ordering::Relaxed);
    }

    async fn resolve_and_pin(&self, url: &Url) -> Result<SocketAddr, NetError> {
        let host = url
            .host_str()
            .ok_or_else(|| NetError::DestinationBlocked("missing host".into()))?;
        let port = url.port_or_known_default().unwrap_or(443);
        let unbracketed = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);

        let addrs: Vec<SocketAddr> = if let Ok(ip) = unbracketed.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            tokio::net::lookup_host((unbracketed, port))
                .await
                .map_err(|e| {
                    self.connection_failures.fetch_add(1, Ordering::Relaxed);
                    NetError::Unreachable(format!("DNS failed: {e}"))
                })?
                .collect()
        };

        if addrs.is_empty() {
            return Err(NetError::Unreachable("DNS returned no addresses".into()));
        }

        // Validate EVERY resolved IP to prevent mixed public+private DNS rebinding.
        for addr in &addrs {
            let ip = addr.ip();
            if ip.is_loopback() {
                if !self.policy.allow_loopback {
                    self.blocked_requests.fetch_add(1, Ordering::Relaxed);
                    return Err(NetError::DestinationBlocked("DNS resolved to loopback".into()));
                }
            } else if !is_public_ip(ip) {
                self.blocked_requests.fetch_add(1, Ordering::Relaxed);
                return Err(NetError::DestinationBlocked(format!(
                    "DNS resolved to non-public IP {ip}"
                )));
            }
        }

        Ok(addrs[0])
    }

    async fn open_tcp(&self, pinned: SocketAddr) -> Result<TcpStream, NetError> {
        if let Some(proxy) = &self.policy.proxy_url {
            let proxy_host = proxy
                .host_str()
                .ok_or_else(|| NetError::ProxyUnavailable("missing proxy host".into()))?;
            let proxy_port = proxy.port_or_known_default().unwrap_or(8080);
            let mut stream = TcpStream::connect((proxy_host, proxy_port))
                .await
                .map_err(|e| {
                    self.connection_failures.fetch_add(1, Ordering::Relaxed);
                    NetError::ProxyUnavailable(format!("proxy connect failed: {e}"))
                })?;
            let _ = stream.set_nodelay(true);

            let authority = match pinned.ip() {
                IpAddr::V6(v6) => format!("[{v6}]:{}", pinned.port()),
                IpAddr::V4(v4) => format!("{v4}:{}", pinned.port()),
            };
            let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
            if !proxy.username().is_empty() || proxy.password().is_some() {
                let creds = format!(
                    "{}:{}",
                    proxy.username(),
                    proxy.password().unwrap_or_default()
                );
                let b64 = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
                req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
            }
            req.push_str("\r\n");
            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| NetError::ProxyUnavailable(format!("proxy write failed: {e}")))?;

            let mut reader = BufReader::new(stream);
            let mut status_line = String::new();
            reader
                .read_line(&mut status_line)
                .await
                .map_err(|e| NetError::ProxyUnavailable(format!("proxy read failed: {e}")))?;
            if !status_line.contains(" 200 ") {
                return Err(NetError::ProxyUnavailable(format!(
                    "proxy refused CONNECT: {}",
                    status_line.trim()
                )));
            }
            loop {
                let mut line = String::new();
                reader
                    .read_line(&mut line)
                    .await
                    .map_err(|e| NetError::ProxyUnavailable(format!("proxy header read: {e}")))?;
                if line == "\r\n" || line == "\n" || line.is_empty() {
                    break;
                }
            }
            Ok(reader.into_inner())
        } else {
            let stream = TcpStream::connect(pinned).await.map_err(|e| {
                self.connection_failures.fetch_add(1, Ordering::Relaxed);
                NetError::Unreachable(format!("TCP connect failed: {e}"))
            })?;
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
    }

    pub async fn get(&self, raw_url: &str, timeout_override_ms: Option<u64>) -> Result<HttpResponse, NetError> {
        let initial = match validate_target_url(raw_url, &self.policy) {
            Ok(u) => u,
            Err(e) => {
                self.blocked_requests.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        };
        let timeout_ms = timeout_override_ms.unwrap_or(self.policy.timeout_ms);
        tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            self.get_inner(initial.clone()),
        )
        .await
        .map_err(|_| NetError::Timeout)?
    }

    async fn get_inner(&self, initial: Url) -> Result<HttpResponse, NetError> {
        let mut current = initial.clone();

        for hop in 0..=self.policy.max_redirects {
            let count = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
            if count > self.policy.max_requests {
                self.blocked_requests.fetch_add(1, Ordering::Relaxed);
                return Err(NetError::RequestLimit);
            }

            let pinned = self.resolve_and_pin(&current).await?;
            let path_and_query = match current.query() {
                Some(q) => format!("{}?{q}", current.path()),
                None => current.path().to_string(),
            };
            let host_header = match current.port() {
                Some(p) => format!("{}:{p}", current.host_str().unwrap_or("")),
                None => current.host_str().unwrap_or("").to_string(),
            };

            let mut req_builder = Request::builder()
                .method(Method::GET)
                .uri(&path_and_query)
                .header("host", &host_header)
                .header("user-agent", &self.policy.user_agent)
                .header(
                    "accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header("accept-encoding", "gzip, deflate, br")
                .header("connection", "close");

            for (k, v) in &self.policy.extra_headers {
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    req_builder = req_builder.header(name, val);
                }
            }

            let req = req_builder
                .body(Empty::<Bytes>::new())
                .map_err(|e| NetError::Unreachable(format!("request build failed: {e}")))?;

            let tcp = self.open_tcp(pinned).await?;

            let (status, headers, raw_body) = if current.scheme() == "https" {
                let hostname = current
                    .host_str()
                    .ok_or_else(|| NetError::DestinationBlocked("missing TLS host".into()))?
                    .to_string();
                let server_name = ServerName::try_from(hostname)
                    .map_err(|_| NetError::DestinationBlocked("invalid TLS server name".into()))?;
                let connector = TlsConnector::from(self.tls_config.clone());
                let tls_stream = connector.connect(server_name, tcp).await.map_err(|e| {
                    self.connection_failures.fetch_add(1, Ordering::Relaxed);
                    NetError::Unreachable(format!("TLS handshake failed: {e}"))
                })?;
                self.send_http1(TokioIo::new(tls_stream), req).await?
            } else {
                self.send_http1(TokioIo::new(tcp), req).await?
            };

            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                if hop == self.policy.max_redirects {
                    return Err(NetError::NavigationBlocked("redirect limit exceeded".into()));
                }
                let loc = headers
                    .get("location")
                    .ok_or_else(|| NetError::NavigationBlocked("missing redirect location".into()))?;
                let next_url = current
                    .join(loc)
                    .map_err(|e| NetError::NavigationBlocked(format!("invalid redirect: {e}")))?;
                current = match validate_target_url(next_url.as_str(), &self.policy) {
                    Ok(u) => u,
                    Err(e) => {
                        self.blocked_requests.fetch_add(1, Ordering::Relaxed);
                        return Err(e);
                    }
                };
                continue;
            }

            let encoding = headers
                .get("content-encoding")
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let body = decode_body(&raw_body, &encoding, self.policy.max_response_bytes)?;
            let content_type = headers
                .get("content-type")
                .cloned()
                .unwrap_or_else(|| "application/octet-stream".to_string());

            return Ok(HttpResponse {
                url: initial,
                final_url: current,
                status: status.as_u16(),
                content_type,
                headers,
                body,
            });
        }

        Err(NetError::NavigationBlocked("redirect loop".into()))
    }

    async fn send_http1<IO>(
        &self,
        io: TokioIo<IO>,
        req: Request<Empty<Bytes>>,
    ) -> Result<(StatusCode, HashMap<String, String>, Vec<u8>), NetError>
    where
        IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| {
                self.connection_failures.fetch_add(1, Ordering::Relaxed);
                NetError::Unreachable(format!("HTTP handshake failed: {e}"))
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let resp = sender.send_request(req).await.map_err(|e| {
            self.connection_failures.fetch_add(1, Ordering::Relaxed);
            NetError::Unreachable(format!("HTTP request failed: {e}"))
        })?;

        let status = resp.status();
        let headers = flatten_headers(resp.headers());

        if let Some(cl) = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
            if cl > self.policy.max_response_bytes {
                return Err(NetError::ResponseTooLarge);
            }
        }

        let mut body = resp.into_body();
        let mut out = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| NetError::Unreachable(format!("body read error: {e}")))?;
            if let Some(data) = frame.data_ref() {
                let total = self
                    .transferred_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed)
                    + data.len() as u64;
                if total > self.policy.max_bytes {
                    return Err(NetError::TransferLimit);
                }
                if out.len() + data.len() > self.policy.max_response_bytes {
                    return Err(NetError::ResponseTooLarge);
                }
                out.extend_from_slice(data);
            }
        }

        Ok((status, headers, out))
    }
}

fn flatten_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (name, value) in headers.iter() {
        if let Ok(v) = value.to_str() {
            map.insert(name.as_str().to_ascii_lowercase(), v.to_string());
        }
    }
    map
}

fn decode_body(raw: &[u8], encoding: &str, max_bytes: usize) -> Result<Vec<u8>, NetError> {
    if raw.is_empty() || encoding.is_empty() || encoding == "identity" {
        return Ok(raw.to_vec());
    }
    let mut out = Vec::new();
    match encoding {
        "gzip" => {
            let mut dec = GzDecoder::new(raw).take((max_bytes + 1) as u64);
            dec.read_to_end(&mut out)
                .map_err(|e| NetError::Unreachable(format!("gzip decode error: {e}")))?;
        }
        "deflate" => {
            let mut dec = DeflateDecoder::new(raw).take((max_bytes + 1) as u64);
            dec.read_to_end(&mut out)
                .map_err(|e| NetError::Unreachable(format!("deflate decode error: {e}")))?;
        }
        "br" => {
            let mut dec = brotli::Decompressor::new(raw, 4096).take((max_bytes + 1) as u64);
            dec.read_to_end(&mut out)
                .map_err(|e| NetError::Unreachable(format!("brotli decode error: {e}")))?;
        }
        _ => return Ok(raw.to_vec()),
    }
    if out.len() > max_bytes {
        return Err(NetError::ResponseTooLarge);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn ssrf_blocks_private_and_metadata_ips() {
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("fe80::1".parse().unwrap()));
        assert!(!is_public_ip("fc00::1".parse().unwrap()));
        assert!(!is_public_ip("2001:db8::1".parse().unwrap()));
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn url_validator_enforces_scheme_host_and_credentials() {
        let policy = NetPolicy::default();
        assert!(validate_target_url("https://example.com/docs?q=1", &policy).is_ok());
        assert!(validate_target_url("http://example.com/", &policy).is_err());
        assert!(validate_target_url("https://127.0.0.1/", &policy).is_err());
        assert!(validate_target_url("https://169.254.169.254/latest/meta-data", &policy).is_err());
        assert!(validate_target_url("https://user:pass@example.com/", &policy).is_err());
        assert!(validate_target_url("https://example.com:8443/", &policy).is_err());
        assert!(validate_target_url("file:///etc/passwd", &policy).is_err());

        let mut dev = NetPolicy::default();
        dev.allow_loopback = true;
        assert!(validate_target_url("http://127.0.0.1:8080/app", &dev).is_ok());
        assert!(validate_target_url("http://example.com/", &dev).is_err());
    }
}
