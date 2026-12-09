//! JSON-RPC waiter registration, stale-ID tracking, and reply dispatch for
//! [`super::SerialSession`] (FastLED/fbuild#2317).
//!
//! Lives in a sibling module so `serial_session.rs` stays under the LOC gate.

#[cfg(test)]
use std::sync::atomic::Ordering;
use tokio::sync::oneshot;

use super::{Inner, RpcEntry, SessionError};

pub(super) struct RpcWaiter {
    pub(super) id: u64,
    pub(super) tx: oneshot::Sender<Result<String, SessionError>>,
    pub(super) request_id: Option<String>,
}

/// Cleans up a registered RPC waiter if `json_rpc` times out or its future is
/// dropped before receiving a reply (FastLED/fbuild#2317).
pub(super) struct RpcWaiterGuard<'a> {
    inner: &'a Inner,
    rpc_id: u64,
    request_id: Option<String>,
    disarmed: bool,
}

impl<'a> RpcWaiterGuard<'a> {
    pub(super) fn new(inner: &'a Inner, rpc_id: u64, request_id: Option<String>) -> Self {
        Self {
            inner,
            rpc_id,
            request_id,
            disarmed: false,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for RpcWaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.inner
                .abandon_rpc_waiter(self.rpc_id, self.request_id.as_deref());
        }
    }
}

enum RpcDispatch {
    Waiter(RpcEntry),
    Stale,
    None,
}

impl Inner {
    /// Registers a new RPC waiter and clears any stale marker for its reused
    /// JSON-RPC `id` so a retry is never poisoned by an earlier timeout.
    pub(super) fn register_rpc_waiter(&self, waiter: RpcWaiter) {
        let mut fifo = self.rpc_fifo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref id) = waiter.request_id {
            self.stale_rpc_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|old| old != id);
        }
        fifo.push_back(RpcEntry {
            id: waiter.id,
            request_id: waiter.request_id,
            tx: Some(waiter.tx),
        });
    }

    /// Removes a specific live RPC waiter by its monotonic `rpc_id`. If the
    /// waiter carried a JSON-RPC `request_id`, records it in `stale_rpc_ids`
    /// so a late reply cannot leak into subsequent unrelated callers.
    pub(super) fn abandon_rpc_waiter(&self, rpc_id: u64, request_id: Option<&str>) {
        let mut fifo = self.rpc_fifo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = fifo
            .iter()
            .position(|entry| entry.id == rpc_id && entry.tx.is_some())
        {
            fifo.remove(pos);
            if let Some(request_id) = request_id {
                let mut stale = self.stale_rpc_ids.lock().unwrap_or_else(|e| e.into_inner());
                if stale.len() == 1024 {
                    stale.pop_front();
                }
                stale.push_back(request_id.to_string());
            }
        }
    }

    fn take_rpc_waiter(&self, reply_id: Option<&str>) -> RpcDispatch {
        let mut fifo = self.rpc_fifo.lock().unwrap_or_else(|e| e.into_inner());
        // Prune dead waiters whose receivers were dropped while preserving
        // preemption placeholders (`tx: None`) until reconnect.
        fifo.retain(|entry| entry.tx.as_ref().is_none_or(|tx| !tx.is_closed()));

        if let Some(id) = reply_id {
            // Prefer an active waiter matching this exact `id` over `stale_rpc_ids`
            // so a reused ID cannot be discarded while a live caller awaits it.
            if let Some(pos) = fifo
                .iter()
                .position(|entry| entry.request_id.as_deref() == Some(id))
            {
                if let Some(entry) = fifo.remove(pos) {
                    return RpcDispatch::Waiter(entry);
                }
            }
            let mut stale = self.stale_rpc_ids.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = stale.iter().position(|old| old == id) {
                stale.remove(pos);
                return RpcDispatch::Stale;
            }
            drop(stale);
            if let Some(pos) = fifo.iter().position(|entry| entry.request_id.is_none()) {
                if let Some(entry) = fifo.remove(pos) {
                    return RpcDispatch::Waiter(entry);
                }
            }
            return RpcDispatch::None;
        }

        match fifo.pop_front() {
            Some(entry) => RpcDispatch::Waiter(entry),
            None => RpcDispatch::None,
        }
    }

    /// Dispatches a `REMOTE:` payload. Returns `true` if the payload was
    /// delivered to an RPC waiter or discarded as stale/preempted, or `false`
    /// if no RPC waiter claimed it and it should fall through to `line_queue`.
    pub(super) fn dispatch_rpc_reply(&self, stripped: &str) -> bool {
        let reply_id = serde_json::from_str::<serde_json::Value>(stripped)
            .ok()
            .and_then(|value| value.get("id").map(ToString::to_string));
        let mut saw_raced_dead_waiter = false;
        loop {
            match self.take_rpc_waiter(reply_id.as_deref()) {
                RpcDispatch::Stale => {
                    #[cfg(test)]
                    self.lines_discarded_for_test
                        .fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                RpcDispatch::Waiter(entry) => match entry.tx {
                    Some(tx) => match tx.send(Ok(stripped.to_string())) {
                        Ok(()) => {
                            #[cfg(test)]
                            self.lines_delivered_for_test
                                .fetch_add(1, Ordering::Relaxed);
                            return true;
                        }
                        Err(_) => {
                            // Receiver dropped in the window between pruning and send;
                            // retry so a live waiter behind it is not starved.
                            saw_raced_dead_waiter = true;
                        }
                    },
                    None => {
                        #[cfg(test)]
                        self.lines_discarded_for_test
                            .fetch_add(1, Ordering::Relaxed);
                        return true;
                    }
                },
                RpcDispatch::None => {
                    if saw_raced_dead_waiter {
                        #[cfg(test)]
                        self.lines_discarded_for_test
                            .fetch_add(1, Ordering::Relaxed);
                        return true;
                    }
                    return false;
                }
            }
        }
    }
}
