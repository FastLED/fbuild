//! Regression tests for JSON-RPC waiter cleanup and reused request IDs
//! (FastLED/fbuild#2317).

use super::*;

async fn connect_custom_write_server<F, Fut>(handler: F) -> SerialSession
where
    F: Fn(usize, usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (Duration, Vec<&'static str>)> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut source) = ws.split();
        let _attach = source.next().await.unwrap().unwrap();
        let attached = serde_json::json!({
            "type": "attached",
            "success": true,
            "message": "ok",
            "writer_pre_acquired": true
        });
        sink.send(tungstenite::Message::Text(attached.to_string().into()))
            .await
            .unwrap();

        let mut writes = 0usize;
        while let Some(Ok(tungstenite::Message::Text(text))) = source.next().await {
            let req: serde_json::Value = serde_json::from_str(&text).unwrap();
            if req["type"] != "write" {
                continue;
            }
            writes += 1;
            let data = req["data"].as_str().unwrap();
            let decoded =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data.as_bytes())
                    .unwrap();
            let (ack_delay, reply_lines) = handler(writes, decoded.len()).await;
            if !ack_delay.is_zero() {
                tokio::time::sleep(ack_delay).await;
            }
            let ack = serde_json::json!({
                "type": "write_ack",
                "success": true,
                "bytes_written": decoded.len(),
                "message": null
            });
            if sink
                .send(tungstenite::Message::Text(ack.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
            if !reply_lines.is_empty() {
                let reply = serde_json::json!({
                    "type": "data",
                    "lines": reply_lines,
                    "current_index": writes
                });
                if sink
                    .send(tungstenite::Message::Text(reply.to_string().into()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    });

    SerialSession::connect(SessionConfig {
        ws_url: format!("ws://127.0.0.1:{port}"),
        port: "COM_TEST".into(),
        baud_rate: 115200,
        auto_reconnect: true,
        verbose: false,
        client_id: "test".into(),
        lease_id: None,
        max_buffered_lines: DEFAULT_MAX_BUFFERED_LINES,
        handshake_timeout: Duration::from_secs(5),
    })
    .await
    .unwrap()
}

/// FastLED/fbuild#2317: a timed-out JSON-RPC request adds its `id` to
/// `stale_rpc_ids`. Retrying with the same `id` must clear or bypass that
/// stale marker; otherwise `dispatch_data_line` discards the retry's valid
/// reply, causing the retry to time out and re-poison `stale_rpc_ids` forever.
#[tokio::test]
async fn timed_out_rpc_retry_with_reused_id_succeeds() {
    with_watchdog(Duration::from_secs(10), async {
        let session = connect_custom_write_server(|writes, _| async move {
            let lines = if writes >= 2 {
                vec![r#"REMOTE:{"jsonrpc":"2.0","id":1,"result":"pong"}"#]
            } else {
                Vec::new()
            };
            (Duration::ZERO, lines)
        })
        .await;

        let req = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let first = session.json_rpc(req, Duration::from_millis(50)).await;
        assert_eq!(first, Err(SessionError::Timeout));

        let retry = session.json_rpc(req, Duration::from_secs(2)).await;
        let reply = retry.expect("retrying with the same JSON-RPC id must not be poisoned");
        let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["id"], 1);
        assert_eq!(parsed["result"], "pong");
        assert!(session.inner.rpc_fifo.lock().unwrap().is_empty());
        assert!(session.inner.stale_rpc_ids.lock().unwrap().is_empty());
        session.close().await;
        assert_line_accounting(&session, 0, "reused-id-retry");
    })
    .await;
}

/// FastLED/fbuild#2317: an `id`-less `json_rpc` that times out must remove its
/// waiter from `rpc_fifo` (and dead waiters must be pruned) so the zombie entry
/// cannot consume the next live `id`-less request's reply.
#[tokio::test]
async fn timed_out_idless_rpc_does_not_steal_next_live_reply() {
    with_watchdog(Duration::from_secs(10), async {
        let (session, _) = connect_to(DaemonKnobs {
            suppress_echo_on_nth_write: Some(1),
            ..Default::default()
        })
        .await;

        let first = session
            .json_rpc(
                r#"REMOTE:{"jsonrpc":"2.0","method":"ping"}"#,
                Duration::from_millis(50),
            )
            .await;
        assert_eq!(first, Err(SessionError::Timeout));

        let second = session
            .json_rpc(
                r#"REMOTE:{"jsonrpc":"2.0","method":"ping","seq":2}"#,
                Duration::from_secs(2),
            )
            .await;
        assert_eq!(
            second,
            Ok(r#"{"jsonrpc":"2.0","method":"ping","seq":2}"#.to_string()),
            "zombie waiter from timed-out id-less RPC must not consume the next live reply"
        );
        assert!(session.inner.rpc_fifo.lock().unwrap().is_empty());
        session.close().await;
        assert_line_accounting(&session, 0, "idless-timeout");
    })
    .await;
}

/// FastLED/fbuild#2317: a write-ack timeout inside `json_rpc` (before awaiting
/// `rpc_rx`) must also clean up its registered `RpcEntry` so it does not eat
/// the next live RPC reply.
#[tokio::test]
async fn write_ack_timeout_does_not_leave_zombie_rpc_waiter() {
    with_watchdog(Duration::from_secs(10), async {
        let session = connect_custom_write_server(|writes, _| async move {
            if writes == 1 {
                (Duration::from_millis(200), Vec::new())
            } else {
                (
                    Duration::ZERO,
                    vec![r#"REMOTE:{"jsonrpc":"2.0","result":"live"}"#],
                )
            }
        })
        .await;

        let first = session
            .json_rpc(
                r#"{"jsonrpc":"2.0","method":"slow_ack"}"#,
                Duration::from_millis(50),
            )
            .await;
        assert_eq!(first, Err(SessionError::Timeout));
        // Let the delayed write_ack arrive and drain from reply_fifo.
        tokio::time::sleep(Duration::from_millis(250)).await;

        let second = session
            .json_rpc(
                r#"{"jsonrpc":"2.0","method":"ping"}"#,
                Duration::from_secs(2),
            )
            .await;
        assert_eq!(
            second,
            Ok(r#"{"jsonrpc":"2.0","result":"live"}"#.to_string()),
            "write-ack timeout must not leave a zombie RpcEntry in rpc_fifo"
        );
        assert!(session.inner.rpc_fifo.lock().unwrap().is_empty());
        session.close().await;
        assert_line_accounting(&session, 0, "write-ack-timeout");
    })
    .await;
}

/// FastLED/fbuild#2317: cancelling an in-flight `json_rpc` future must not leave
/// a dead waiter in `rpc_fifo` that steals the next live request's reply.
#[tokio::test]
async fn cancelled_rpc_future_does_not_steal_next_live_reply() {
    with_watchdog(Duration::from_secs(10), async {
        let (session, _) = connect_to(DaemonKnobs {
            suppress_echo_on_nth_write: Some(1),
            ..Default::default()
        })
        .await;

        let cancelled = tokio::time::timeout(
            Duration::from_millis(50),
            session.json_rpc(
                r#"REMOTE:{"jsonrpc":"2.0","method":"dropped"}"#,
                Duration::from_secs(5),
            ),
        )
        .await;
        assert!(cancelled.is_err(), "outer timeout should cancel the future");

        let live = session
            .json_rpc(
                r#"REMOTE:{"jsonrpc":"2.0","method":"after-cancel"}"#,
                Duration::from_secs(2),
            )
            .await;
        assert_eq!(
            live,
            Ok(r#"{"jsonrpc":"2.0","method":"after-cancel"}"#.to_string())
        );
        assert!(session.inner.rpc_fifo.lock().unwrap().is_empty());
        session.close().await;
        assert_line_accounting(&session, 0, "cancelled-rpc");
    })
    .await;
}

/// FastLED/fbuild#2317: a late reply for a timed-out `id`-ed request must still
/// be discarded as stale rather than delivered to a subsequent `id`-less
/// request.
#[tokio::test]
async fn late_reply_for_timed_out_id_does_not_corrupt_subsequent_idless_request() {
    with_watchdog(Duration::from_secs(10), async {
        let session = connect_custom_write_server(|writes, _| async move {
            let lines = if writes == 2 {
                vec![
                    r#"REMOTE:{"jsonrpc":"2.0","id":1,"result":"late-stale"}"#,
                    r#"REMOTE:{"jsonrpc":"2.0","result":"fresh"}"#,
                ]
            } else {
                Vec::new()
            };
            (Duration::ZERO, lines)
        })
        .await;

        let first = session
            .json_rpc(
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                Duration::from_millis(50),
            )
            .await;
        assert_eq!(first, Err(SessionError::Timeout));

        let second = session
            .json_rpc(
                r#"{"jsonrpc":"2.0","method":"idless"}"#,
                Duration::from_secs(2),
            )
            .await;
        assert_eq!(
            second,
            Ok(r#"{"jsonrpc":"2.0","result":"fresh"}"#.to_string())
        );
        assert!(session.inner.rpc_fifo.lock().unwrap().is_empty());
        session.close().await;
        assert_line_accounting(&session, 0, "late-stale-before-idless");
    })
    .await;
}

/// FastLED/fbuild#2317: even if a dead waiter with a closed `oneshot::Sender`
/// is present in `rpc_fifo`, `dispatch_data_line` must prune it and deliver
/// the reply to the live waiter behind it.
#[tokio::test]
async fn dispatch_prunes_closed_waiter_before_delivering_to_live_waiter() {
    with_watchdog(Duration::from_secs(10), async {
        let (session, _) = connect_to(DaemonKnobs::default()).await;
        let (dead_tx, dead_rx) = oneshot::channel();
        drop(dead_rx);
        let (live_tx, live_rx) = oneshot::channel();
        session.inner.rpc_fifo.lock().unwrap().extend([
            RpcEntry {
                id: 100,
                request_id: None,
                tx: Some(dead_tx),
            },
            RpcEntry {
                id: 101,
                request_id: None,
                tx: Some(live_tx),
            },
        ]);

        session
            .inner
            .dispatch_data_line(r#"REMOTE:{"jsonrpc":"2.0","result":"ok"}"#.into());
        assert_eq!(
            live_rx.await.unwrap(),
            Ok(r#"{"jsonrpc":"2.0","result":"ok"}"#.into())
        );
        assert!(session.inner.rpc_fifo.lock().unwrap().is_empty());
        session.close().await;
        assert_line_accounting(&session, 0, "prune-closed-waiter");
    })
    .await;
}
