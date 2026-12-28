//! The daemon offers an application to a paired controller and waits for a verified reboot.
use axum::{Router, body::Bytes, http::StatusCode, routing::get};
use fbuild_core::{FbuildError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{future::IntoFuture, time::Duration};
const LAN_PORT: u16 = 8131;
const LAN_WAKE_PORT: u16 = 8132;
const DENIED: StatusCode = StatusCode::UNAUTHORIZED;

/// Extract the bare controller name from a Link target such as `kitchen` or `@user/kitchen`.
fn short_target_name(target: &str) -> &str {
    target.rsplit('/').next().unwrap_or(target)
}

/// Best-effort UDP broadcast nudge on port 8132 so LAN FastLED Link controllers
/// wake immediately (< 50 ms) instead of waiting up to `poll_interval_ms` (12 s).
/// Carries no credentials or URLs; the board still polls the authenticated broker.
async fn send_lan_wake(lan_ip: std::net::Ipv4Addr, target: &str) {
    let Ok(sock) = tokio::net::UdpSocket::bind((lan_ip, 0)).await else {
        return;
    };
    let _ = sock.set_broadcast(true);
    let payload = format!("FLINK_WAKE {}\n", short_target_name(target));
    let bytes = payload.as_bytes();
    let octets = lan_ip.octets();
    let subnet_bcast = std::net::Ipv4Addr::new(octets[0], octets[1], octets[2], 255);
    let _ = sock.send_to(bytes, (subnet_bcast, LAN_WAKE_PORT)).await;
    let _ = sock
        .send_to(bytes, (std::net::Ipv4Addr::BROADCAST, LAN_WAKE_PORT))
        .await;
}
fn key() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn hash(s: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(s))
}
#[derive(Serialize, Deserialize)]
pub struct Session {
    pub origin: String,
    pub token: String,
    pub lan: Option<std::net::Ipv4Addr>,
}
fn err(e: reqwest::Error) -> FbuildError {
    let msg = if e.status() == Some(DENIED) {
        "Sign in again with fbuild login".into()
    } else {
        e.without_url().to_string()
    };
    FbuildError::Other(format!("FastLED Link: {msg}"))
}
fn client() -> Result<reqwest::Client> {
    fbuild_core::http::device_client().map_err(err)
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
    lan_ip: Option<std::net::Ipv4Addr>,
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
                    let app =
                        Router::new().route(&format!("/{path}"), get(move || async move { image }));
                    return tokio::select! {
                        result=self.transfer(target,data,Some(url),Some(ip))=>result,
                        _=axum::serve(listener,app).into_future()=>Err(FbuildError::DeployFailed("Link LAN listener closed".into()))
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
        lan_ip: Option<std::net::Ipv4Addr>,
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
            tokio::time::sleep(Duration::from_millis(300)).await;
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
}
