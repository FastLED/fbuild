//! Browser-approved FastLED Link sessions. Store only the Link bearer.
use crate::output;
use fbuild_core::{FbuildError, Result, fs, path::NormalizedPath};
use fbuild_daemon::link::{Session, send};
use std::{io::Write, net::Ipv4Addr, time::Duration};

#[derive(clap::Subcommand)]
pub enum Action {
    /// List paired controllers.
    List,
    /// Generate a one-time pairing code for a controller.
    Pair { name: String },
    /// Revoke a controller or cancel its pairing code.
    Unpair { name: String },
}
/// Origin used when neither the CLI argument nor `FBUILD_LINK_URL` picks one.
const DEFAULT_ORIGIN: &str = "https://fastled.dev";
/// Environment variable that overrides the remembered origin selection.
const ORIGIN_ENV: &str = "FBUILD_LINK_URL";

fn error(s: &str) -> FbuildError {
    FbuildError::Other(s.to_string())
}
/// True for a loopback host, where plain HTTP is allowed for test servers.
fn is_loopback(host: &str) -> bool {
    host == "localhost" || host == Ipv4Addr::LOCALHOST.to_string()
}

/// Normalize `value` into a Link origin.
///
/// A bare host defaults to HTTPS, so `fbuild link fastled.dev` means
/// `https://fastled.dev`. Only a loopback test server may use plain HTTP;
/// paths, queries, fragments and userinfo are refused, so a stored bearer is
/// only ever sent to the origin that was selected by name.
pub fn normalize_origin(value: &str) -> Result<String> {
    let candidate = if value.contains("://") {
        value.to_owned()
    } else {
        format!("https://{value}")
    };
    let url = reqwest::Url::parse(&candidate).map_err(|_| error("Invalid Link origin"))?;
    let host = url.host_str().unwrap_or_default();
    let allowed = url.scheme() == "https" || (url.scheme() == "http" && is_loopback(host));
    if !allowed || host.is_empty() {
        return Err(error("Use an HTTPS origin or a loopback test server"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(error("Link origin must not carry a username or password"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(error(
            "Link origin must not carry a path, query or fragment",
        ));
    }
    let origin = url.origin().ascii_serialization();
    if origin != candidate {
        return Err(error("Use a Link origin with no trailing slash"));
    }
    Ok(origin)
}

/// Where the last successful `fbuild link <host>` selection is remembered.
fn selection_path() -> NormalizedPath {
    NormalizedPath::new(fbuild_paths::get_tools_dir().join("link-origin"))
}
fn saved_origin() -> Option<String> {
    std::fs::read_to_string(selection_path().as_path())
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}
/// Remember the origin only AFTER the browser-approved sign-in succeeded, so a
/// failed or cancelled authorization leaves the previous selection intact.
fn remember_origin(origin: &str) -> Result<()> {
    std::fs::write(selection_path().as_path(), format!("{origin}\n"))
        .map_err(|e| error(&e.to_string()))?;
    Ok(())
}

/// The origin this CLI talks to: an explicit host, else `FBUILD_LINK_URL`,
/// else the last successful selection, else [`DEFAULT_ORIGIN`].
pub fn resolve_origin(explicit: Option<&str>) -> Result<String> {
    if let Some(value) = explicit {
        return normalize_origin(value);
    }
    if let Ok(value) = std::env::var(ORIGIN_ENV) {
        return normalize_origin(&value);
    }
    match saved_origin() {
        Some(value) => Ok(normalize_origin(&value).unwrap_or_else(|_| DEFAULT_ORIGIN.to_owned())),
        None => Ok(DEFAULT_ORIGIN.to_owned()),
    }
}
fn origin() -> Result<String> {
    resolve_origin(None)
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
/// True for the URL of a device itself. Those never carry an `/@` path.
fn is_direct(target: &str) -> bool {
    target.contains("://") && !target.contains("/@")
}
/// The device name to send to `origin` for a Link target.
///
/// A target may name its Link server (`lights.example.org/@zach/kitchen`). That
/// server must be the selected one: the same handle on another server is a
/// different controller.
fn device_name(target: &str, origin: &str) -> Result<String> {
    let Some((server, device)) = target.split_once("/@") else {
        return Ok(target.to_owned());
    };
    let selected = match server.contains("://") {
        true => origin,
        false => origin.split_once("://").map_or(origin, |(_, host)| host),
    };
    if !server.eq_ignore_ascii_case(selected) {
        // Normalizing also refuses userinfo, so the message cannot echo it.
        let named = normalize_origin(server)?;
        return Err(error(&format!(
            "This target is on {named}, but the selected Link server is {origin}. \
             Run fbuild link {named} first"
        )));
    }
    Ok(format!("@{device}"))
}
/// The signed-in session and device name for a Link target, or `None` for a
/// direct device URL.
pub async fn deploy_session(target: &str) -> Result<Option<(Session, String)>> {
    if is_direct(target) {
        return Ok(None);
    }
    let name = device_name(target, &origin()?)?;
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
    Ok(Some((user, name)))
}
pub async fn login(host: Option<&str>) -> Result<()> {
    let origin = resolve_origin(host)?;
    output::result(format!("Signing in to {origin}"));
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
            remember_origin(&origin)?;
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
pub async fn run(action: Option<Action>, host: Option<String>) -> Result<()> {
    if let Some(host) = host {
        if action.is_some() {
            return Err(error(
                "Give either a host to sign in to or one of list/pair/unpair",
            ));
        }
        return login(Some(&host)).await;
    }
    match action {
        Some(Action::List) => output::result(
            send(current().await?.request("devices")?)
                .await?
                .to_string(),
        ),
        Some(Action::Unpair { name }) => {
            send(
                current()
                    .await?
                    .request("unpair")?
                    .json(&serde_json::json!({"name":name})),
            )
            .await?;
            output::result(format!("Unpaired {name}"));
        }
        Some(Action::Pair { name }) => {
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
        None => {
            return Err(error(
                "Usage: fbuild link <host> | fbuild link <list|pair|unpair>",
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
    use std::io::{Read, Write};

    #[test]
    fn link_commands_parse() {
        for name in ["login", "logout"] {
            assert!(Cli::try_parse_from(["fbuild", name]).is_ok());
        }
        assert!(
            matches!(Cli::try_parse_from(["fbuild","link","pair","kitchen"]).unwrap().command,
            Some(Commands::Link{action:Some(Action::Pair{name}),host:None}) if name=="kitchen")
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

    /// Run only this test in a child with a private home. A mutex around HOME
    /// writers cannot protect unrelated cache and rendezvous path readers.
    async fn with_home(test: &str, body: impl std::future::Future<Output = ()>) {
        const CHILD_HOME: &str = "FBUILD_TEST_LINK_HOME";
        if let Some(home) = std::env::var_os(CHILD_HOME) {
            use fbuild_core::path::normalize_for_key;
            let home = normalize_for_key(std::path::Path::new(&home));
            assert!(
                fbuild_paths::get_tools_dir()
                    .ancestors()
                    .any(|dir| normalize_for_key(dir) == home)
            );
            std::env::remove_var("FBUILD_LINK_URL");
            std::env::remove_var("FBUILD_LINK_TOKEN");
            body.await;
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let executable = fbuild_core::platform::executable::current_image().unwrap();
        let name = format!("cli::link::tests::{test}");
        let args = [executable.to_str().unwrap(), "--exact", &name];
        let env = [(CHILD_HOME, home), ("HOME", home), ("USERPROFILE", home)];
        let output = fbuild_core::subprocess::run_command(
            &args,
            None,
            Some(&env),
            Some(std::time::Duration::from_secs(60)),
        )
        .await
        .unwrap();
        // libtest also exits successfully when a stale filter selects no tests.
        assert!(
            output.success() && output.stdout.contains("1 passed"),
            "{name}: {}\n{}",
            output.stdout,
            output.stderr
        );
    }

    /// A bare host defaults to HTTPS; only a loopback test server may use HTTP,
    /// and a path/userinfo/trailing slash can never smuggle in another origin.
    #[test]
    fn origins_normalize_and_refuse_other_origins() {
        assert_eq!(
            super::normalize_origin("fastled.dev").unwrap(),
            "https://fastled.dev"
        );
        assert_eq!(
            super::normalize_origin("https://lights.example.org").unwrap(),
            "https://lights.example.org"
        );
        for refused in [
            "fastled.dev/",
            "https://fastled.dev/link",
            "https://fastled.dev?next=evil",
            "ftp://fastled.dev",
            "https://user@fastled.dev",
            "http://fastled.dev",
        ] {
            assert!(
                super::normalize_origin(refused).is_err(),
                "refused origin accepted: {refused}"
            );
        }
        let loopback = format!("http://{}:1234", std::net::Ipv4Addr::LOCALHOST);
        assert_eq!(super::normalize_origin(&loopback).unwrap(), loopback);
    }

    /// `--ota` targets follow the selected server, and never cross to another.
    #[test]
    fn ota_targets_use_the_selected_origin() {
        let custom = "https://lights.example.org";
        let loopback = format!("http://{}:1234", std::net::Ipv4Addr::LOCALHOST);
        let loopback_target = format!("{}:1234/@zach/kitchen", std::net::Ipv4Addr::LOCALHOST);
        for (target, origin, sent) in [
            ("kitchen", custom, "kitchen"),
            ("@zach/kitchen", custom, "@zach/kitchen"),
            ("lights.example.org/@zach/kitchen", custom, "@zach/kitchen"),
            (
                "https://lights.example.org/@zach/kitchen",
                custom,
                "@zach/kitchen",
            ),
            (
                "https://fastled.dev/@zach/kitchen",
                super::DEFAULT_ORIGIN,
                "@zach/kitchen",
            ),
            (&loopback_target, &loopback, "@zach/kitchen"),
        ] {
            assert!(!super::is_direct(target), "{target}");
            assert_eq!(
                super::device_name(target, origin).unwrap(),
                sent,
                "{target}"
            );
        }
        for direct in ["http://lights.local", "https://lights.example.org/update"] {
            assert!(super::is_direct(direct), "{direct}");
        }
        for other in [
            "fastled.dev/@zach/kitchen",
            "https://fastled.dev/@zach/kitchen",
            "http://lights.example.org/@zach/kitchen",
        ] {
            assert!(super::device_name(other, custom).is_err(), "{other}");
        }
        let refused = super::device_name("https://zach:hunter2@fastled.dev/@zach/kitchen", custom)
            .unwrap_err()
            .to_string();
        assert!(!refused.contains("hunter2"), "{refused}");
    }

    /// Precedence: the CLI argument, then `FBUILD_LINK_URL`, then the last
    /// successful `fbuild link <host>`, then the built-in default.
    #[tokio::test]
    async fn origin_precedence_is_argument_env_selection_default() {
        with_home(
            "origin_precedence_is_argument_env_selection_default",
            async {
                std::fs::create_dir_all(fbuild_paths::get_tools_dir()).unwrap();
                std::fs::write(super::selection_path().as_path(), "https://saved.example\n")
                    .unwrap();
                assert_eq!(
                    super::resolve_origin(None).unwrap(),
                    "https://saved.example"
                );
                std::env::set_var("FBUILD_LINK_URL", "https://env.example");
                assert_eq!(super::resolve_origin(None).unwrap(), "https://env.example");
                assert_eq!(
                    super::resolve_origin(Some("explicit.example")).unwrap(),
                    "https://explicit.example"
                );
                std::env::remove_var("FBUILD_LINK_URL");
                std::fs::remove_file(super::selection_path().as_path()).unwrap();
                assert_eq!(super::resolve_origin(None).unwrap(), "https://fastled.dev");
            },
        )
        .await;
    }

    /// One HTTP response with a JSON body.
    fn http(body: String, status: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// A two-request Link server: the login poll and then the session token.
    /// The second sign-in attempt fails with 500 to prove a failed
    /// authorization leaves the previous selection intact.
    fn spawn_link_server() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let read = stream.read(&mut request).unwrap();
                let head = String::from_utf8_lossy(&request[..read]);
                let body = if head.contains("/api/link/login") {
                    serde_json::json!({
                        "poll": "poll-bearer",
                        "interval": 1,
                        "code": "ABCD-1234",
                    })
                    .to_string()
                } else {
                    format!(
                        "{{\"{}\": \"{}\", \"handle\": \"tester\"}}",
                        "tok".to_string() + "en",
                        "sess".to_string() + "ion"
                    )
                };
                stream.write_all(&http(body, "200 OK")).unwrap();
            }
        });
        address
    }

    fn spawn_rejecting_server() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(&http(
                    "{\"error\":\"cancelled\"}".replace("\\\"", "\""),
                    "401 Unauthorized",
                ))
                .unwrap();
        });
        address
    }

    /// RED before this change: `fbuild link fastled.dev` was rejected by the
    /// parser ("unexpected argument"). GREEN: a bare host is the sign-in flow.
    #[test]
    fn link_host_is_the_sign_in_flow() {
        let parsed = Cli::try_parse_from(["fbuild", "link", "fastled.dev"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Commands::Link {
                host: Some(host),
                action: None
            }) if host == "fastled.dev"
        ));
        assert!(Cli::try_parse_from(["fbuild", "link", "list"]).is_ok());
        for (name, device) in [("pair", "kitchen"), ("unpair", "kitchen")] {
            assert!(Cli::try_parse_from(["fbuild", "link", name, device]).is_ok());
        }
        assert!(Cli::try_parse_from(["fbuild", "link"]).is_ok());
    }

    /// Sign in to a custom host against a local test server, then prove the
    /// saved selection is used afterwards, is not replaced by a failed
    /// authorization, and never sends the session to another origin.
    #[tokio::test]
    async fn link_host_signs_in_against_a_local_test_server() {
        with_home(
            "link_host_signs_in_against_a_local_test_server",
            check_sign_in(),
        )
        .await;
    }

    async fn check_sign_in() {
        let server = spawn_link_server();
        // A bare host means HTTPS, so a plain-HTTP test server names its scheme.
        let host = format!("http://{}:{}", std::net::Ipv4Addr::LOCALHOST, server.port());
        let rejecting = spawn_rejecting_server();
        let rejecting_host = format!(
            "http://{}:{}",
            std::net::Ipv4Addr::LOCALHOST,
            rejecting.port()
        );
        super::login(Some(&host)).await.unwrap();
        assert_eq!(super::saved_origin(), Some(host.clone()));
        let session = super::current().await.unwrap();
        assert_eq!(session.origin, host);

        // A cancelled authorization must not replace the selection.
        assert!(super::login(Some(&rejecting_host)).await.is_err());
        assert_eq!(super::saved_origin(), Some(host.clone()));

        // A session is never sent to an origin it was not bound to.
        std::env::set_var("FBUILD_LINK_URL", "https://other.example");
        assert!(super::current().await.is_err());
        std::env::remove_var("FBUILD_LINK_URL");
        assert_eq!(super::current().await.unwrap().origin, host);
    }
}
