//! Integration test for `GET /plotter` (FastLED/fbuild#1076 Phase 2).
//!
//! Mirrors the `test_emu_endpoint.rs` pattern: build a minimal `Router`
//! wired exactly like `main.rs`, spawn it on an ephemeral port, and assert
//! the route round-trips with the expected content — catching route-
//! registration regressions without needing the full production binary.

use axum::Router;
use axum::routing::get;
use fbuild_daemon::handlers::plotter;
use std::net::SocketAddr;
use std::time::Duration;

fn build_test_app() -> Router {
    Router::new().route("/plotter", get(plotter::plotter_page))
}

async fn spawn_test_server() -> SocketAddr {
    let app = build_test_app();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("axum::serve should not fail in test");
    });
    addr
}

/// The `/plotter` route is registered and serves a self-contained HTML
/// page that attaches to the existing `/ws/serial-monitor` WebSocket.
#[tokio::test]
async fn plotter_route_serves_html_page() {
    let addr = spawn_test_server().await;

    let resp = fbuild_core::http::client_with_timeout(Duration::from_secs(10))
        .get(format!("http://{}/plotter", addr))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("GET /plotter should not drop the connection");

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.starts_with("text/html"),
        "expected text/html, got {content_type}"
    );

    let body = resp.text().await.expect("body should be readable");
    assert!(
        body.contains("/ws/serial-monitor"),
        "must use the existing serial monitor websocket"
    );
    assert!(body.contains("<title>fbuild Serial Plotter</title>"));
    assert!(body.contains("color-scheme: dark;"));
    assert!(!body.contains("prefers-color-scheme"));
}

/// Exercise the exact dependency-free parser embedded in the served page.
/// Node is only a test runtime. The shipped plotter runs in the browser.
#[tokio::test]
#[ignore = "requires Node.js to exercise the embedded browser parser (#2752)"]
async fn jsonl_sensor_stream() {
    let html = include_str!("../../web/plotter/index.html");
    let (_, script) = html
        .split_once(r#"<script id="jsonl-stream">"#)
        .expect("JSONL parser");
    let (parser, _) = script.split_once("</script>").expect("end of parser");
    let cases = r#"
        const assert = require('node:assert/strict');
        const pending = new PendingLines(3);
        for (let i = 0; i < 5000; i++) pending.push(String(i));
        assert.deepEqual(pending.take(), ['4997', '4998', '4999']);
        assert.equal(pending.take(), null);
        pending.push('x'.repeat(9000));
        pending.push('');
        assert.deepEqual(pending.take(), ['x'.repeat(8192), '']);
        const p = new PlotStream(2);
        const header = {plot:'header', names:['A','B'], digital:[true,false], units:['','cm']};
        const feed = o => p.read(JSON.stringify(o));
        const row = (...values) => feed({plot:'row',values});
        row(0,4);
        assert.equal(p.header, null);
        feed(header);
        row(0,4);
        p.read('boot after 42 ms');
        p.read('0,1');
        p.read('{"plot":"row"');
        p.read('{"plot":"row","values":[1,1e999]}');
        feed({id:1,result:2});
        row(0);
        row(1,null);
        row(true,1);
        row(2,1);
        feed({...header,names:['A','A']});
        feed({...header,units:['cm']});
        feed({...header,digital:['yes',false]});
        feed({...header,interval_ms:-1});
        feed({plot:'header',names:Array.from({length:33},(_,i)=>String(i))});
        feed(header);
        assert.deepEqual(p.rows,[[0,4]]);
        row(1,5);
        row(0,6);
        assert.deepEqual(p.rows,[[1,5],[0,6]]);
        feed({...header,units:['','mm']});
        assert.deepEqual(p.rows,[]);
        feed({plot:'header',names:['C']});
        row(-1.5);
        assert.deepEqual(p.rows,[[-1.5]]);
        p.clear();
        row(8);
        assert.deepEqual(p.rows,[[8]]);
    "#;
    let script = format!("{parser}\n{cases}");
    let output = fbuild_core::subprocess::run_command(
        &["node", "-e", &script],
        None,
        None,
        Some(Duration::from_secs(10)),
    )
    .await
    .expect("run Node.js");
    assert!(output.success(), "{}", output.stderr);
}
