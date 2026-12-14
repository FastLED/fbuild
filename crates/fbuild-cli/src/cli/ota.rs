//! HTTP OTA credentials stay in this process, out of daemon requests and logs.
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use fbuild_core::{FbuildError, Result};
use fbuild_deploy::ota::{Target, read_image};

use crate::output;

async fn connect(url: &str, user: Option<String>, stdin: bool) -> Result<Target> {
    let password = if stdin {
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
    let mut target = Target::new(url, user, password)?;
    target
        .authenticate(|| {
            if !io::stdin().is_terminal() {
                return Err(FbuildError::Other(
                    "OTA authentication required. Use --ota-password-stdin".into(),
                ));
            }
            Ok(rpassword::prompt_password("OTA password: ")?)
        })
        .await?;
    Ok(target)
}

async fn upload(target: Target, path: PathBuf) -> Result<()> {
    let image = read_image(&path).await?;
    output::progress(format!("Uploading {} bytes via HTTP OTA...", image.len()));
    target.upload(image).await?;
    output::progress("Upload accepted. Waiting for the OTA service to return...");
    target.wait_for_reconnect().await?;
    output::result("OTA service reachable. FastLED does not report a firmware version.");
    Ok(())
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
    let device = connect(&url, ota_user, ota_password_stdin).await?;
    let image = if skip_build {
        fbuild_deploy::ota::existing_image(Path::new(&project_dir), environment.as_deref())?
    } else {
        super::build::run_build(
            project_dir,
            environment,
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
        .ok_or_else(|| fbuild_core::FbuildError::Other("Build returned no OTA application".into()))?
        .into()
    };
    upload(device, image).await
}
