//! FastLED OTA client. Credentials are sent only to the local daemon.
use crate::{daemon_client, output};
use fbuild_core::{FbuildError, Result};
use fbuild_daemon::handlers::operations::OtaRequest;
use std::io::{self, IsTerminal};
use std::time::Duration;

fn daemon_error(err: reqwest::Error) -> FbuildError {
    FbuildError::DaemonError(err.to_string())
}

#[allow(clippy::too_many_arguments)]
pub async fn deploy(
    url: String,
    ota_user: Option<String>,
    ota_password_stdin: bool,
    project_dir: String,
    environment: Option<String>,
    clean: bool,
    clean_all: bool,
    verbose: bool,
    no_timestamp: bool,
    skip_build: bool,
    shrink_mode: fbuild_build::shrink::ShrinkMode,
    prebuilt_policy: fbuild_build::prebuilt::PrebuiltPolicy,
) -> Result<()> {
    // A Link target is sent by device name: its server is the session's origin.
    let (link, url) = match super::link::deploy_session(&url).await? {
        Some((session, name)) => (Some(session), name),
        None => (None, url),
    };
    if link.is_some() && (ota_password_stdin || ota_user.is_some()) {
        return Err(FbuildError::Other("Named devices use fbuild login. Use --ota-user and --ota-password-stdin only with HTTP URLs".into()));
    }
    let password = if ota_password_stdin {
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Err(FbuildError::Other(
                "Expected a password line on stdin".into(),
            ));
        }
        Some(line.trim_end_matches(['\r', '\n']).to_owned())
    } else {
        None
    };
    let artifact = if skip_build {
        daemon_client::ensure_daemon_running().await?;
        None
    } else {
        Some(
            super::build::run_build(
                project_dir.clone(),
                environment.clone(),
                clean,
                clean_all,
                verbose,
                None,
                false,
                true,
                false,
                None,
                None,
                no_timestamp,
                None,
                false,
                shrink_mode,
                prebuilt_policy,
            )
            .await?
            .ok_or_else(|| FbuildError::Other("Build returned no OTA application".into()))?,
        )
    };
    let mut req = OtaRequest {
        project_dir,
        environment,
        artifact,
        url,
        user: ota_user,
        password,
        link,
    };
    let client =
        fbuild_core::http::device_client().map_err(|e| FbuildError::DaemonError(e.to_string()))?;
    let endpoint = format!("{}/api/deploy/ota", fbuild_paths::get_daemon_url());
    let send = |req: &OtaRequest| {
        client
            .post(&endpoint)
            .json(req)
            .timeout(Duration::from_secs(210))
            .send()
    };
    output::progress("Deploying firmware over Wi-Fi...");
    let mut response = send(&req).await.map_err(daemon_error)?;
    // Only the anonymous preflight can return 401. Never retry a firmware POST.
    if response.status() == reqwest::StatusCode::UNAUTHORIZED && req.password.is_none() {
        if !io::stdin().is_terminal() {
            return Err(FbuildError::Other(
                "OTA authentication required. Use --ota-password-stdin".into(),
            ));
        }
        req.password = Some(rpassword::prompt_password("OTA password: ")?);
        response = send(&req).await.map_err(daemon_error)?;
    }
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(FbuildError::DaemonError(
            "This daemon lacks HTTP OTA support. Update the daemon alongside the CLI.".into(),
        ));
    }
    let result: daemon_client::OperationResponse = response.json().await.map_err(daemon_error)?;
    if !result.success {
        return Err(FbuildError::DeployFailed(result.message));
    }
    output::result(result.message);
    Ok(())
}
