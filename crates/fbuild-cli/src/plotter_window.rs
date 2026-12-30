//! Desktop companion for `fbuild plotter`. The native event loop must own
//! the process main thread. Keep GUI libraries out of the CLI and daemon.
use kernal_api::async_engine;
use kernal_api::webview::{
    ExternalWebviewHost, WebviewError, WebviewPermissions, WebviewWindowOptions,
};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args()
        .nth(1)
        .ok_or("launch with fbuild plotter")?;
    if !is_plotter_url(&url) {
        return Err("expected a loopback fbuild plotter URL".into());
    }
    let window = WebviewWindowOptions::new("fbuild Serial Plotter", 1080, 720)?;
    let runtime = async_engine::RuntimeBuilder::multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()?;
    let host = ExternalWebviewHost::new(runtime.handle())?;
    let client = host.client();
    let (sender, receiver) = std::sync::mpsc::channel();
    runtime
        .handle()
        .launch(async move {
            let result = async {
                let view = client
                    .open_webview_with_options(&url, window, WebviewPermissions::deny_all())
                    .await?;
                view.wait_until_loaded(Duration::from_secs(15)).await?;
                view.wait_for_terminal().await
            }
            .await;
            let _ = sender.send(result);
            let _ = client.request_exit();
        })
        .detach();
    host.run();
    match receiver.try_recv()? {
        Ok(()) | Err(WebviewError::WindowClosed) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn is_plotter_url(url: &str) -> bool {
    let Some((port, path)) = url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    port.parse::<std::num::NonZeroU16>().is_ok()
        && (path == "plotter" || path.starts_with("plotter?"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_daemon_plotter_urls() {
        assert!(is_plotter_url(
            "http://127.0.0.1:49200/plotter?port=%2Fdev%2FttyUSB0"
        ));
        assert!(is_plotter_url("http://127.0.0.1:49200/plotter"));
        assert!(!is_plotter_url("http://127.0.0.1:42@other/plotter"));
        assert!(!is_plotter_url("http://127.0.0.1:42/other"));
    }
}
