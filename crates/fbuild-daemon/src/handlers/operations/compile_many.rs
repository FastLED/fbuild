//! One batch, one cache owner. Serialize overlapping batches and ordinary
//! builds through the same project locks without reordering the input.
use std::sync::Arc;

use axum::{Json, extract::State, http::StatusCode};
use fbuild_build::compile_many::{CompileManyRequest, CompileManyResult};
use fbuild_core::path::NormalizedPath;

use super::OperationGuard;
use crate::{context::DaemonContext, models::OperationResponse};

type Reject = (StatusCode, Json<Box<OperationResponse>>);

fn reject(status: StatusCode, message: impl ToString) -> Reject {
    (
        status,
        Json(Box::new(OperationResponse::fail(
            uuid::Uuid::new_v4().to_string(),
            message.to_string(),
        ))),
    )
}

pub async fn compile_many(
    State(ctx): State<Arc<DaemonContext>>,
    Json(req): Json<CompileManyRequest>,
) -> Result<Json<CompileManyResult>, Reject> {
    let mut projects = std::collections::BTreeSet::new();
    for path in &req.sketches {
        if !path.is_absolute() {
            return Err(reject(
                StatusCode::BAD_REQUEST,
                "expected absolute project paths",
            ));
        }
        if !projects.insert(NormalizedPath::from(path.as_path())) {
            return Err(reject(
                StatusCode::BAD_REQUEST,
                format!("duplicate project: {}", path.display()),
            ));
        }
    }
    let _operation = OperationGuard::new(
        &ctx,
        fbuild_core::DaemonState::Building,
        Some(format!("Building {} sketches", projects.len())),
    );
    let mut locks = Vec::with_capacity(projects.len());
    let acquire = async {
        for path in projects {
            locks.push(ctx.project_lock(path.as_path()).lock_owned().await);
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30 * 60), acquire)
        .await
        .map_err(|_| {
            reject(
                StatusCode::SERVICE_UNAVAILABLE,
                "timed out waiting for batch project locks",
            )
        })?;

    fbuild_build::compile_many::compile_many(req)
        .await
        .map(Json)
        .map_err(|error| reject(StatusCode::BAD_REQUEST, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn compile_many_rejects_relative_and_duplicate_projects_before_building() {
        let (shutdown_tx, _rx) = tokio::sync::watch::channel(false);
        let ctx = Arc::new(DaemonContext::new(0, shutdown_tx, ".".into()));
        let project = tempfile::tempdir().unwrap();
        for (sketches, reason) in [
            (vec!["relative".into()], "absolute"),
            (
                vec![project.path().to_owned(), project.path().join(".")],
                "duplicate",
            ),
        ] {
            let req = CompileManyRequest {
                board: "uno".into(),
                sketches,
                framework_jobs: None,
                sketch_jobs: None,
                profile: fbuild_core::BuildProfile::Release,
                shrink: Default::default(),
                prebuilt_libs: Default::default(),
                verbose: false,
                pio_env: Default::default(),
                diag_stage2: false,
            };
            let (status, Json(error)) = compile_many(State(ctx.clone()), Json(req))
                .await
                .unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(error.message.contains(reason), "{}", error.message);
        }
    }
}
