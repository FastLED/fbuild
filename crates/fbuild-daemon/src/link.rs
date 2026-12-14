//! The daemon offers an application to a paired controller and waits for a verified reboot.
use axum::{Router, body::Bytes, http::StatusCode, routing::get};
use fbuild_core::{FbuildError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{future::IntoFuture, time::Duration};
const LAN_PORT: u16 = 8131;
const DENIED: StatusCode = StatusCode::UNAUTHORIZED;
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
                        result=self.transfer(target,data,Some(url))=>result,
                        _=axum::serve(listener,app).into_future()=>Err(FbuildError::DeployFailed("Link LAN listener closed".into()))
                    };
                }
            }
            self.transfer(target, data, None).await
        };
        tokio::time::timeout(timeout, transfer).await.map_err(|_| {
            FbuildError::DeployFailed("Link timed out waiting for boot confirmation".into())
        })?
    }
    async fn transfer(&self, target: &str, data: Bytes, lan: Option<String>) -> Result<String> {
        let offer = send(
            self.request("offer")?
                .json(&json!({"target":target,"size":data.len(),"sha":hash(&data),"lan":lan})),
        )
        .await?;
        let id = offer["id"]
            .as_str()
            .ok_or_else(|| FbuildError::Other("Missing Link job ID".into()))?;
        let request = |path: &str| -> Result<_> {
            Ok(self
                .request(path)?
                .header("x-link-target", target)
                .header("x-link-job", id))
        };
        loop {
            let s = send(request("status")?).await?;
            if s["done"] == true {
                let path = if s["relay"] == true { "relay" } else { "LAN" };
                return Ok(format!(
                    "FastLED Link via {path}: running firmware SHA-256 confirmed after reboot"
                ));
            }
            if s["upload"] == true {
                send(request("upload")?.body(data.clone())).await?;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}
