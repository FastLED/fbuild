//! Browser-approved FastLED Link sessions. Store only the Link bearer.
use crate::output;
use fbuild_core::{FbuildError, Result, fs, path::NormalizedPath};
use fbuild_daemon::link::{Session, send};
use std::{io::Write, time::Duration};

#[derive(clap::Subcommand)]
pub enum Action {
    /// List paired controllers.
    List,
    /// Generate a one-time pairing code for a controller.
    Pair { name: String },
    /// Revoke a controller or cancel its pairing code.
    Unpair { name: String },
}
fn error(s: &str) -> FbuildError {
    FbuildError::Other(s.to_string())
}
fn origin() -> Result<String> {
    let value = std::env::var("FBUILD_LINK_URL").unwrap_or_else(|_| "https://fastled.dev".into());
    let url = reqwest::Url::parse(&value).map_err(|_| error("Invalid FBUILD_LINK_URL"))?;
    if !(url.scheme() == "https" || url.scheme() == "http" && url.host_str() == Some("127.0.0.1"))
        || url.origin().ascii_serialization() != value
    {
        return Err(error(
            "Use an HTTPS origin with no trailing slash or a loopback test server",
        ));
    }
    Ok(value)
}
fn path() -> NormalizedPath {
    NormalizedPath::new(fbuild_paths::get_tools_dir().join("link-session"))
}
fn save(token: &str, origin: &str) -> Result<()> {
    let dir = fbuild_paths::get_tools_dir();
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    write!(file, "{origin}\n{token}")?;
    file.persist(path()).map_err(|e| e.error)?;
    Ok(())
}
pub async fn current() -> Result<Session> {
    let origin = origin()?;
    let missing = || error("Run fbuild login for this Link server first");
    let data = fs::read_to_string(path()).await.map_err(|_| missing())?;
    let token = data
        .split_once('\n')
        .filter(|(site, _)| *site == origin)
        .ok_or_else(missing)?
        .1
        .to_owned();
    Ok(Session {
        origin,
        token,
        lan: None,
    })
}
pub async fn deploy_session(target: &str) -> Result<Option<Session>> {
    if target.contains("://") && !target.starts_with("https://fastled.dev/@") {
        return Ok(None);
    }
    let mut user = current().await?;
    if std::env::var_os("FBUILD_LINK_RELAY").is_none() {
        let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
        // Route selection only. UDP connect sends no packets.
        if socket.connect("192.0.2.1:9").await.is_ok() {
            if let std::net::IpAddr::V4(ip) = socket.local_addr()?.ip() {
                user.lan = Some(ip);
            }
        }
    }
    Ok(Some(user))
}
pub async fn login() -> Result<()> {
    let origin = origin()?;
    let http = fbuild_core::http::device_client().map_err(|e| error(&e.to_string()))?;
    let init = send(http.post(format!("{origin}/api/link/login"))).await?;
    let missing = || error("Incomplete response from Link server");
    let poll = init["poll"].as_str().ok_or_else(missing)?;
    let mut interval = init["interval"].as_u64().unwrap_or(5);
    output::result(format!(
        "Open https://github.com/login/device and enter {}",
        init["code"].as_str().ok_or_else(missing)?
    ));
    loop {
        tokio::time::sleep(Duration::from_secs(interval.clamp(1, 60))).await;
        let data = send(
            http.post(format!("{origin}/api/link/session"))
                .bearer_auth(poll),
        )
        .await?;
        if let Some(token) = data["token"].as_str() {
            fs::create_dir_all(fbuild_paths::get_tools_dir()).await?;
            save(token, &origin)?;
            output::result(format!(
                "Signed in as @{} for seven days",
                data["handle"].as_str().ok_or_else(missing)?
            ));
            return Ok(());
        }
        interval = data["interval"].as_u64().ok_or_else(missing)?;
    }
}
pub async fn logout() -> Result<()> {
    send(current().await?.request("logout")?).await?;
    fs::remove_file(path()).await?;
    output::result("Signed out of FastLED Link");
    Ok(())
}
pub async fn run(action: Action) -> Result<()> {
    match action {
        Action::List => output::result(
            send(current().await?.request("devices")?)
                .await?
                .to_string(),
        ),
        Action::Unpair { name } => {
            send(
                current()
                    .await?
                    .request("unpair")?
                    .json(&serde_json::json!({"name":name})),
            )
            .await?;
            output::result(format!("Unpaired {name}"));
        }
        Action::Pair { name } => {
            let data = send(
                current()
                    .await?
                    .request("pair")?
                    .json(&serde_json::json!({"name":name})),
            )
            .await?;
            output::result(format!(
                "Pairing code for {name} (10 minutes): {}",
                data["code"]
                    .as_str()
                    .ok_or_else(|| error("Missing pairing code"))?
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::args::{Cli, Commands};
    use super::Action;
    use clap::Parser;

    #[test]
    fn link_commands_parse() {
        for name in ["login", "logout"] {
            assert!(Cli::try_parse_from(["fbuild", name]).is_ok());
        }
        assert!(
            matches!(Cli::try_parse_from(["fbuild","link","pair","kitchen"]).unwrap().command,
            Some(Commands::Link{action:Action::Pair{name}}) if name=="kitchen")
        );
        for target in [
            "kitchen",
            "@zach/kitchen",
            "fastled.dev/@zach/kitchen",
            "https://fastled.dev/@zach/kitchen",
        ] {
            assert!(
                matches!(Cli::try_parse_from(["fbuild","deploy","--ota",target]).unwrap().command,
                Some(Commands::Deploy{ota:Some(value),..}) if value==target)
            );
        }
    }
}
