//! Exercise the OTA transport against a FastLED-style HTTP endpoint.
use fbuild_deploy::ota::Target;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

#[tokio::test]
async fn ota_uploads_application_with_basic_auth_and_checks_reconnect() {
    let project = tempfile::tempdir().unwrap();
    let dir = fbuild_paths::BuildLayout::new(
        project.path().into(),
        "esp32c6".into(),
        fbuild_core::BuildProfile::Release,
    )
    .resolve();
    std::fs::create_dir_all(&dir).unwrap();
    let firmware = [0xe9; 128];
    std::fs::write(dir.join("firmware.bin"), firmware).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for method in ["GET /", "POST /update", "GET /"] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            assert!(headers.starts_with(&format!("{method} HTTP/1.1")));
            assert!(headers.contains("Basic YWRtaW46dGVzdA=="));
            if method.starts_with("POST") {
                assert!(headers.to_lowercase().contains("content-length: 128\r\n"));
                let mut body = [0; 128];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(body, firmware);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                .unwrap();
        }
    });
    let device = Target::new(&url, None, Some("test".into())).unwrap();
    assert!(device.authenticate().await.unwrap());
    let path = fbuild_deploy::ota::existing_image(project.path(), Some("esp32c6")).unwrap();
    let image = fbuild_deploy::ota::read_image(&path).await.unwrap();
    device.upload(image).await.unwrap();
    device.wait_for_reconnect().await.unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn ota_does_not_retry_a_rejected_password_or_follow_redirects() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for status in ["401 Unauthorized", "307 Temporary Redirect"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let device = Target::new(&url, None, Some("sensitive".into())).unwrap();
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            while !data.ends_with(b"\r\n\r\n") {
                data.push(socket.read_u8().await.unwrap());
            }
            assert!(data.starts_with(b"GET "));
            let reply =
                format!("HTTP/1.1 {status}\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n");
            socket.write_all(reply.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(device.authenticate(), server);
        let message = result.unwrap_err().to_string();
        assert!(message.contains(&status[..3]), "{message}");
        assert!(!message.contains("sensitive"));
    }
}

#[tokio::test(start_paused = true)]
async fn ota_reconnect_has_a_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let target = fbuild_deploy::ota::Target::new(&url, None, None).unwrap();
    let err = target.wait_for_reconnect().await.unwrap_err();
    assert!(err.to_string().contains("did not reconnect"));
}

#[tokio::test]
async fn ota_interrupted_reply_is_not_success() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let device = fbuild_deploy::ota::Target::new(&url, None, None).unwrap();
    let server = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut data = Vec::new();
        while !data.ends_with(b"\r\n\r\n") {
            data.push(socket.read_u8().await.unwrap());
        }
        assert!(data.starts_with(b"POST /update "));
        let mut image = [0; 128];
        socket.read_exact(&mut image).await.unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nO")
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(device.upload(vec![0xe9; 128]), server);
    assert!(result.is_err());
}
