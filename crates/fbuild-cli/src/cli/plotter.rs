//! Launch the daemon's Serial Plotter in a native window or the system browser.
//! Both use the same page, port selector, and serial-monitor WebSocket.

use crate::daemon_client;
use crate::output;
use fbuild_core::FbuildError;
use fbuild_core::platform::executable;

use super::build::open_in_browser;

/// Build the `/plotter` URL for the daemon at `base_url`, optionally
/// pinning a port via the `?port=` query param. Pure — no I/O — so it's
/// directly testable without a running daemon.
pub fn plotter_url(base_url: &str, port: Option<&str>) -> String {
    match port {
        Some(p) => format!("{base_url}/plotter?port={}", percent_encode_query(p)),
        None => format!("{base_url}/plotter"),
    }
}

/// Minimal percent-encoding for the handful of characters that show up in
/// a serial port name (`COM3`, `/dev/ttyUSB0`, ...) but aren't safe unescaped
/// in a URL query value. Deliberately small — not a general-purpose encoder.
fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Use only the viewer installed beside this CLI. Never search the project
/// directory or PATH for an executable to open a daemon session.
async fn open_native(url: &str) -> fbuild_core::Result<()> {
    let viewer = executable::current_image_sibling(executable::native_name("fbuild-plotter"))?;
    if !viewer.is_file() {
        return Err(FbuildError::Other(format!(
            "native viewer missing at {viewer}"
        )));
    }
    let mut cmd = fbuild_core::platform::process::tokio_command(viewer.as_os_str());
    cmd.arg(url);
    let status = fbuild_core::platform::process::spawn_tokio_contained(&mut cmd)?
        .wait()
        .await?;
    if !status.success() {
        return Err(FbuildError::Other(format!(
            "native viewer exited with {status}"
        )));
    }
    Ok(())
}

pub async fn run_plotter(
    port: Option<String>,
    browser: bool,
    native: bool,
) -> fbuild_core::Result<()> {
    daemon_client::ensure_daemon_running().await?;
    let url = plotter_url(&fbuild_paths::get_daemon_url(), port.as_deref());
    output::progress(format!("Opening Serial Plotter: {url}"));
    if !browser {
        match open_native(&url).await {
            Ok(()) => {
                output::result(url);
                return Ok(());
            }
            Err(e) if native => {
                return Err(FbuildError::Other(format!(
                    "{e}. Try fbuild plotter --browser or open {url}"
                )));
            }
            Err(e) => output::warn(format!("{e}. Trying the system browser.")),
        }
    }
    if let Err(e) = open_in_browser(&url).await {
        output::warn(format!("failed to open browser: {}", e));
        output::warn(format!("open this URL manually: {}", url));
    }
    output::result(url);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn plotter_with_no_args_has_no_port() {
        let cli = Cli::try_parse_from(["fbuild", "plotter"]).expect("parse");
        match cli.command {
            Some(Commands::Plotter {
                port: None,
                browser: false,
                ..
            }) => (),
            _ => panic!("expected Commands::Plotter"),
        }
    }

    #[test]
    fn plotter_port_flag_parses() {
        let cli = Cli::try_parse_from(["fbuild", "plotter", "--port", "COM3"]).expect("parse");
        match cli.command {
            Some(Commands::Plotter {
                port,
                browser: false,
                ..
            }) => assert_eq!(port.as_deref(), Some("COM3")),
            _ => panic!("expected Commands::Plotter"),
        }
    }

    #[test]
    fn plotter_window_selection() {
        for flag in ["--native", "--browser"] {
            let cli =
                Cli::try_parse_from(["fbuild", "plotter", flag, "-p", "/dev/pts/31"]).unwrap();
            let Some(Commands::Plotter {
                port,
                browser,
                native,
            }) = cli.command
            else {
                panic!("expected plotter")
            };
            assert_eq!(browser, flag == "--browser");
            assert_eq!(native, !browser);
            assert_eq!(port.as_deref(), Some("/dev/pts/31"));
        }
        assert!(Cli::try_parse_from(["fbuild", "plotter", "--browser", "--native"]).is_err());
    }

    #[test]
    fn plotter_url_without_port() {
        assert_eq!(
            plotter_url("http://127.0.0.1:49200", None),
            "http://127.0.0.1:49200/plotter"
        );
    }

    #[test]
    fn plotter_url_with_com_port_is_unescaped() {
        assert_eq!(
            plotter_url("http://127.0.0.1:49200", Some("COM3")),
            "http://127.0.0.1:49200/plotter?port=COM3"
        );
    }

    #[test]
    fn plotter_url_with_unix_device_path_is_percent_encoded() {
        assert_eq!(
            plotter_url("http://127.0.0.1:49200", Some("/dev/ttyUSB0")),
            "http://127.0.0.1:49200/plotter?port=%2Fdev%2FttyUSB0"
        );
    }

    #[test]
    fn percent_encode_query_leaves_safe_chars_alone() {
        assert_eq!(percent_encode_query("abc-DEF_123.~"), "abc-DEF_123.~");
    }
}
