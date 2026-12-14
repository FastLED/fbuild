//! HTTP OTA credentials stay in this process, out of daemon requests and logs.
use std::io::{self, IsTerminal};
use std::path::PathBuf;

use fbuild_core::{FbuildError, Result};
use fbuild_deploy::ota::{Target, read_image};

use crate::output;

pub async fn connect(url: &str, user: Option<String>, stdin: bool) -> Result<Target> {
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

pub async fn upload(target: Target, path: PathBuf) -> Result<()> {
    let image = read_image(&path).await?;
    output::progress(format!("Uploading {} bytes via HTTP OTA...", image.len()));
    target.upload(image).await?;
    output::progress("Upload accepted. Waiting for the OTA service to return...");
    target.wait_for_reconnect().await?;
    output::result("OTA service reachable. FastLED does not report a firmware version.");
    Ok(())
}
