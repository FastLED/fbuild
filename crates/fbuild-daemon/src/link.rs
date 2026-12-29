//! The daemon offers an application to a paired controller and waits for a verified reboot.
use axum::{
    Router,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use fbuild_core::{FbuildError, Result};
use flate2::{Compression, write::ZlibEncoder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::OnceLock;
use std::{future::IntoFuture, time::Duration};
const LAN_PORT: u16 = 8131;
const LAN_WAKE_PORT: u16 = 8132;
const DENIED: StatusCode = StatusCode::UNAUTHORIZED;
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Extract the bare controller name from a Link target such as `kitchen` or `@user/kitchen`.
fn short_target_name(target: &str) -> &str {
    target.rsplit('/').next().unwrap_or(target)
}

fn peer_cache_path() -> fbuild_core::path::NormalizedPath {
    fbuild_core::path::NormalizedPath::new(fbuild_paths::get_daemon_dir().join("link_peers.json"))
}

async fn load_peer_map(path: &Path) -> BTreeMap<String, String> {
    fbuild_core::fs::read_to_string(path)
        .await
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

async fn load_cached_peer_ip_from(path: &Path, target: &str) -> Option<Ipv4Addr> {
    let map = load_peer_map(path).await;
    let key = short_target_name(target).to_ascii_lowercase();
    map.get(&key)
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .filter(|ip| ip.is_private())
}

async fn save_cached_peer_ip_to(path: &Path, target: &str, ip: Ipv4Addr) {
    if !ip.is_private() {
        return;
    }
    let key = short_target_name(target).to_ascii_lowercase();
    let mut map = load_peer_map(path).await;
    let val = ip.to_string();
    if map.get(&key).map(String::as_str) == Some(val.as_str()) {
        return;
    }
    map.insert(key, val);
    if let Some(parent) = path.parent() {
        let _ = fbuild_core::fs::create_dir_all(parent).await;
    }
    if let Ok(json) = serde_json::to_string_pretty(&map) {
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        if fbuild_core::fs::write(&tmp, json).await.is_ok() {
            let _ = fbuild_core::fs::rename(&tmp, path).await;
        }
    }
}

/// Look up the last observed private LAN IPv4 for a Link target (FastLED/fbuild#2724).
pub async fn load_cached_peer_ip(target: &str) -> Option<Ipv4Addr> {
    load_cached_peer_ip_from(peer_cache_path().as_path(), target).await
}

async fn record_cached_peer_ip(target: &str, peer: SocketAddr) {
    if let IpAddr::V4(v4) = peer.ip() {
        save_cached_peer_ip_to(peer_cache_path().as_path(), target, v4).await;
    }
}

/// Send a UDP datagram to the cached unicast peer IP (if known) plus the subnet
/// and limited broadcast addresses so Eero/mesh DTIM broadcast drops never stall
/// Link wake or pre-erase nudges (FastLED/fbuild#2724).
async fn send_lan_udp_nudge(lan_ip: Ipv4Addr, target: &str, payload: &[u8]) {
    let Ok(sock) = tokio::net::UdpSocket::bind((lan_ip, 0)).await else {
        return;
    };
    let _ = sock.set_broadcast(true);
    if let Some(peer_ip) = load_cached_peer_ip(target).await {
        let _ = sock.send_to(payload, (peer_ip, LAN_WAKE_PORT)).await;
    }
    let octets = lan_ip.octets();
    let subnet_bcast = Ipv4Addr::new(octets[0], octets[1], octets[2], 255);
    let _ = sock.send_to(payload, (subnet_bcast, LAN_WAKE_PORT)).await;
    let _ = sock
        .send_to(payload, (Ipv4Addr::BROADCAST, LAN_WAKE_PORT))
        .await;
}

/// Best-effort UDP unicast + broadcast wake nudge on port 8132 so LAN FastLED
/// Link controllers wake immediately (< 50 ms) instead of waiting up to
/// `poll_interval_ms` (12 s). Carries no credentials or URLs; the board still
/// polls the authenticated broker.
async fn send_lan_wake(lan_ip: Ipv4Addr, target: &str) {
    let payload = format!("FLINK_WAKE {}\n", short_target_name(target));
    send_lan_udp_nudge(lan_ip, target, payload.as_bytes()).await;
}

/// Compute RFC 2104 HMAC-SHA256 hex digest using `sha2::Sha256` (no extra crate).
pub(crate) fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k_block[i] ^ 0x36;
        opad[i] = k_block[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    format!("{:x}", outer.finalize())
}

/// Format a `FLINK_PREPARE` payload (optionally authenticated with `fleet_key`).
pub fn format_lan_prepare_payload(
    target: &str,
    size_hint: Option<u64>,
    fleet_key: Option<&str>,
    timestamp_sec: Option<u64>,
) -> String {
    let short = short_target_name(target);
    let valid_size = size_hint.filter(|&s| s > 0 && s <= 8 * 1024 * 1024);
    if let (Some(fkey), Some(ts)) = (fleet_key.filter(|k| !k.is_empty()), timestamp_sec) {
        let sign_input = match valid_size {
            Some(sz) => format!("FLINK_PREPARE {short} {sz} {ts}"),
            None => format!("FLINK_PREPARE {short} {ts}"),
        };
        let mac = hmac_sha256_hex(fkey.as_bytes(), sign_input.as_bytes());
        return format!("{sign_input} {mac}\n");
    }
    match valid_size {
        Some(sz) => format!("FLINK_PREPARE {short} {sz}\n"),
        None => format!("FLINK_PREPARE {short}\n"),
    }
}

/// Fire an early `FLINK_PREPARE` nudge on UDP 8132 before compiling so the
/// target ESP32 pre-erases its next OTA partition in parallel with host build
/// (FastLED/fbuild#2724, FastLED/FastLED#5901). Sends two packets 30 ms apart
/// for reliability across Wi-Fi mesh networks.
pub async fn send_lan_prepare(lan_ip: Ipv4Addr, target: &str, size_hint: Option<u64>) {
    let payload = format_lan_prepare_payload(target, size_hint, None, None);
    send_lan_udp_nudge(lan_ip, target, payload.as_bytes()).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    send_lan_udp_nudge(lan_ip, target, payload.as_bytes()).await;
}
fn key() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Check if an HTTP `Accept-Encoding` header advertises `deflate` support
/// (FastLED/FastLED#5905), rejecting explicit `q=0` per RFC 9110 §12.5.3.
fn accepts_deflate(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|token| {
            let mut parts = token.split(';');
            let enc = parts.next().unwrap_or("").trim();
            if !enc.eq_ignore_ascii_case("deflate") {
                return false;
            }
            for param in parts {
                if let Some((k, v)) = param.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("q") {
                        return v.trim().parse::<f32>().map(|q| q > 0.0).unwrap_or(false);
                    }
                }
            }
            true
        })
}

/// Zlib-compress firmware with `Compression::default()` (~45 ms on host, ~36%
/// smaller wire payload over LAN). Returns `None` if compression does not
/// shrink the payload.
fn encode_zlib_fast(data: &[u8]) -> Option<Bytes> {
    let mut encoder = ZlibEncoder::new(
        Vec::with_capacity(data.len() * 2 / 3),
        Compression::default(),
    );
    encoder.write_all(data).ok()?;
    let compressed = encoder.finish().ok()?;
    (compressed.len() < data.len()).then(|| Bytes::from(compressed))
}
fn hash(s: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(s))
}
#[derive(Serialize, Deserialize)]
pub struct Session {
    pub origin: String,
    pub token: String,
    pub lan: Option<Ipv4Addr>,
}
fn err(e: reqwest::Error) -> FbuildError {
    let msg = if e.status() == Some(DENIED) {
        "Sign in again with fbuild login".into()
    } else {
        e.without_url().to_string()
    };
    FbuildError::Other(format!("FastLED Link: {msg}"))
}
static LINK_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// Process-wide pooled HTTP/TLS client for FastLED Link broker requests
/// (FastLED/fbuild#2729). Avoids building a fresh `reqwest::Client` and redoing
/// TLS handshakes on every `/status` poll.
fn client() -> Result<&'static reqwest::Client> {
    if let Some(existing) = LINK_HTTP_CLIENT.get() {
        return Ok(existing);
    }
    let created = fbuild_core::http::device_client().map_err(err)?;
    Ok(LINK_HTTP_CLIENT.get_or_init(|| created))
}
pub async fn send(req: reqwest::RequestBuilder) -> Result<Value> {
    req.timeout(Duration::from_secs(25))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(err)?
        .json()
        .await
        .map_err(err)
}
fn format_done_message(
    target: &str,
    bytes: usize,
    offered_lan: bool,
    via_relay: bool,
    elapsed: f64,
) -> String {
    let path = if via_relay { "relay" } else { "LAN" };
    tracing::info!(
        target,
        path,
        bytes,
        elapsed_s = format!("{elapsed:.2}"),
        "FastLED Link OTA confirmed"
    );
    if via_relay && offered_lan {
        return format!(
            "FastLED Link via relay: running firmware SHA-256 confirmed after reboot \
             (hint: LAN port {LAN_PORT} was unreachable — allow TCP {LAN_PORT} on your host firewall for ~10x faster LAN OTA)"
        );
    }
    format!("FastLED Link via {path}: running firmware SHA-256 confirmed after reboot")
}

async fn maybe_retry_lan_wake(
    lan_ip: Option<Ipv4Addr>,
    target: &str,
    elapsed: Duration,
    retries_sent: &mut u8,
) {
    let Some(ip) = lan_ip else {
        return;
    };
    let due = (*retries_sent == 0 && elapsed >= Duration::from_millis(250))
        || (*retries_sent == 1 && elapsed >= Duration::from_millis(650));
    if due {
        *retries_sent += 1;
        send_lan_wake(ip, target).await;
    }
}

impl Session {
    pub fn request(&self, path: &str) -> Result<reqwest::RequestBuilder> {
        Ok(client()?
            .post(format!("{}/api/link/{path}", self.origin))
            .bearer_auth(&self.token))
    }
    pub(crate) async fn deploy(&self, target: &str, data: Vec<u8>) -> Result<String> {
        let data = Bytes::from(data);
        let timeout = Duration::from_secs(180);
        // Tie the listener lifetime to this RPC, including cancellation.
        let transfer = async {
            if let Some(ip) = self.lan.filter(|ip| ip.is_private()) {
                if let Ok(listener) = tokio::net::TcpListener::bind((ip, LAN_PORT)).await {
                    let path = key();
                    let url = format!("http://{}/{path}", listener.local_addr()?);
                    let image = data.clone();
                    let compressed = encode_zlib_fast(&data);
                    let target_for_peer = target.to_string();
                    let app = Router::new().route(
                        &format!("/{path}"),
                        get(
                            move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                                  headers: HeaderMap| {
                                let image = image.clone();
                                let compressed = compressed.clone();
                                let target_name = target_for_peer.clone();
                                async move {
                                    record_cached_peer_ip(&target_name, peer).await;
                                    if accepts_deflate(&headers) {
                                        if let Some(z) = compressed {
                                            return (
                                                StatusCode::OK,
                                                [(header::CONTENT_ENCODING, "deflate")],
                                                z,
                                            )
                                                .into_response();
                                        }
                                    }
                                    (StatusCode::OK, image).into_response()
                                }
                            },
                        ),
                    );
                    return tokio::select! {
                        result=self.transfer(target,data,Some(url),Some(ip))=>result,
                        _=axum::serve(
                            listener,
                            app.into_make_service_with_connect_info::<SocketAddr>(),
                        ).into_future()=>Err(FbuildError::DeployFailed("Link LAN listener closed".into()))
                    };
                }
            }
            self.transfer(target, data, None, None).await
        };
        tokio::time::timeout(timeout, transfer).await.map_err(|_| {
            FbuildError::DeployFailed("Link timed out waiting for boot confirmation".into())
        })?
    }
    async fn transfer(
        &self,
        target: &str,
        data: Bytes,
        lan: Option<String>,
        lan_ip: Option<Ipv4Addr>,
    ) -> Result<String> {
        let offer_started = std::time::Instant::now();
        let offered_lan = lan.is_some();
        let offer = send(
            self.request("offer")?
                .json(&json!({"target":target,"size":data.len(),"sha":hash(&data),"lan":lan})),
        )
        .await?;
        let id = offer["id"]
            .as_str()
            .ok_or_else(|| FbuildError::Other("Missing Link job ID".into()))?;
        if let Some(ip) = lan_ip {
            send_lan_wake(ip, target).await;
        }
        let request = |path: &str| -> Result<_> {
            Ok(self
                .request(path)?
                .header("x-link-target", target)
                .header("x-link-job", id))
        };
        let mut wake_retries_sent = 0u8;
        let mut relay_warned = false;
        loop {
            let s = send(request("status")?).await?;
            if s["done"] == true {
                return Ok(format_done_message(
                    target,
                    data.len(),
                    offered_lan,
                    s["relay"] == true,
                    offer_started.elapsed().as_secs_f64(),
                ));
            }
            if s["upload"] == true {
                if offered_lan && !relay_warned {
                    relay_warned = true;
                    tracing::warn!(
                        target,
                        port = LAN_PORT,
                        "FastLED Link LAN OTA failed; falling back to cloud relay (check host firewall TCP port {})",
                        LAN_PORT
                    );
                }
                send(request("upload")?.body(data.clone())).await?;
            } else {
                maybe_retry_lan_wake(
                    lan_ip,
                    target,
                    offer_started.elapsed(),
                    &mut wake_retries_sent,
                )
                .await;
            }
            tokio::time::sleep(STATUS_POLL_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_target_name_strips_handle_prefix() {
        assert_eq!(short_target_name("kitchen"), "kitchen");
        assert_eq!(
            short_target_name("@zackees/kitchen-flowring"),
            "kitchen-flowring"
        );
        assert_eq!(
            short_target_name("fastled.dev/@zackees/sea-shell"),
            "sea-shell"
        );
    }

    #[tokio::test]
    async fn peer_ip_cache_roundtrips_private_ipv4_and_rejects_public() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("link_peers.json");
        save_cached_peer_ip_to(
            &path,
            "@zackees/bathroom-hallway",
            Ipv4Addr::new(192, 168, 1, 114),
        )
        .await;
        save_cached_peer_ip_to(&path, "public-node", Ipv4Addr::new(8, 8, 8, 8)).await;
        assert_eq!(
            load_cached_peer_ip_from(&path, "bathroom-hallway").await,
            Some(Ipv4Addr::new(192, 168, 1, 114))
        );
        assert_eq!(
            load_cached_peer_ip_from(&path, "Bathroom-Hallway").await,
            Some(Ipv4Addr::new(192, 168, 1, 114))
        );
        assert_eq!(load_cached_peer_ip_from(&path, "public-node").await, None);
    }

    #[test]
    fn format_lan_prepare_payload_supports_plain_size_and_hmac() {
        assert_eq!(
            format_lan_prepare_payload("@zackees/bathroom-hallway", None, None, None),
            "FLINK_PREPARE bathroom-hallway\n"
        );
        assert_eq!(
            format_lan_prepare_payload("bathroom-hallway", Some(1396528), None, None),
            "FLINK_PREPARE bathroom-hallway 1396528\n"
        );
        let signed = format_lan_prepare_payload(
            "bathroom-hallway",
            Some(1396528),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
            Some(1798500000),
        );
        let parts: Vec<&str> = signed.trim().split(' ').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0], "FLINK_PREPARE");
        assert_eq!(parts[1], "bathroom-hallway");
        assert_eq!(parts[2], "1396528");
        assert_eq!(parts[3], "1798500000");
        assert_eq!(parts[4].len(), 64);
    }

    #[test]
    fn shared_client_reuses_same_instance() {
        let a = client().unwrap() as *const reqwest::Client;
        let b = client().unwrap() as *const reqwest::Client;
        assert_eq!(a, b);
    }

    #[test]
    fn accepts_deflate_parses_accept_encoding_tokens() {
        let mut h = HeaderMap::new();
        assert!(!accepts_deflate(&h));

        h.insert(header::ACCEPT_ENCODING, "gzip, br".parse().unwrap());
        assert!(!accepts_deflate(&h));

        h.insert(header::ACCEPT_ENCODING, "x-deflate".parse().unwrap());
        assert!(!accepts_deflate(&h));

        h.insert(
            header::ACCEPT_ENCODING,
            "gzip, Deflate;q=1.0".parse().unwrap(),
        );
        assert!(accepts_deflate(&h));

        h.insert(
            header::ACCEPT_ENCODING,
            "gzip, deflate;q=0".parse().unwrap(),
        );
        assert!(!accepts_deflate(&h));
    }

    #[test]
    fn encode_zlib_fast_shrinks_and_roundtrips_byte_identically() {
        use std::io::Read as _;
        let mut payload = Vec::with_capacity(65536);
        for i in 0..16384u32 {
            payload.extend_from_slice(&(i % 64).to_le_bytes());
        }
        let compressed = encode_zlib_fast(&payload).expect("compressible payload");
        assert!(compressed.len() < payload.len() / 2);

        let mut decoder = flate2::read::ZlibDecoder::new(compressed.as_ref());
        let mut roundtrip = Vec::new();
        decoder.read_to_end(&mut roundtrip).unwrap();
        assert_eq!(roundtrip, payload);
    }
}
