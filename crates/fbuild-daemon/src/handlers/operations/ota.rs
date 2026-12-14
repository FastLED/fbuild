//! HTTP OTA skips serial discovery and uses the artifact from the build RPC.
use super::common::OperationGuard;
use crate::context::DaemonContext;
use crate::models::OperationResponse;
use axum::{Json, extract::State, http::StatusCode};
use fbuild_core::{Result, path::NormalizedPath};
use fbuild_deploy::ota::{Target, existing_image, read_image};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc};

// Deliberately no Debug implementation: the password is transient.
#[derive(Serialize, Deserialize)]
pub struct OtaRequest {
    pub project_dir: String,
    pub environment: Option<String>,
    pub artifact: Option<String>,
    pub url: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub link: Option<crate::link::Session>,
}

async fn transfer(req: OtaRequest) -> Result<Option<String>> {
    let path = match req.artifact {
        Some(path) => NormalizedPath::new(path),
        None => existing_image(Path::new(&req.project_dir), req.environment.as_deref())?,
    };
    if let Some(link) = req.link {
        return link
            .deploy(&req.url, read_image(&path).await?)
            .await
            .map(Some);
    }
    let target = Target::new(&req.url, req.user, req.password)?;
    if !target.authenticate().await? {
        return Ok(None);
    }
    let image = read_image(&path).await?;
    target.upload(image).await?;
    target.wait_for_reconnect().await?;
    Ok(Some(
        "OTA upload accepted and service reachable. FastLED does not report a firmware version."
            .into(),
    ))
}

pub async fn deploy_ota(
    State(ctx): State<Arc<DaemonContext>>,
    Json(req): Json<OtaRequest>,
) -> (StatusCode, Json<OperationResponse>) {
    let id = uuid::Uuid::new_v4().to_string();
    let _guard = OperationGuard::new(
        &ctx,
        fbuild_core::DaemonState::Deploying,
        Some("FastLED HTTP OTA".into()),
    );
    let (status, response) = match transfer(req).await {
        Ok(Some(message)) => (StatusCode::OK, OperationResponse::ok(id, message)),
        Ok(None) => (
            StatusCode::UNAUTHORIZED,
            OperationResponse::fail(id, "OTA password required".into()),
        ),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            OperationResponse::fail(id, err.to_string()),
        ),
    };
    (status, Json(response))
}
