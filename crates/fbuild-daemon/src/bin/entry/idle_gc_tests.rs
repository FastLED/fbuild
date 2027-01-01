use fbuild_core::channel;

use super::*;

fn ctx() -> Arc<DaemonContext> {
    let (tx, _rx) = tokio::sync::watch::channel(false);
    Arc::new(DaemonContext::new(0, tx, ".".to_string()))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_arriving_during_the_pass_is_admitted_at_once_and_stops_it() {
    let ctx = ctx();
    let (started_tx, mut started_rx) = channel::unbounded();
    let (arrived_tx, mut arrived_rx) = channel::unbounded::<()>();
    let (answer_tx, mut answer_rx) = channel::unbounded();
    let mut gc = IdleGc::new(true);
    gc.start(&ctx, move |keep_going| {
        started_tx.send(keep_going()).expect("report");
        arrived_rx.blocking_recv().expect("build arrival");
        answer_tx.send(keep_going()).expect("report");
    });
    let wait = Duration::from_secs(10);
    let started = tokio::time::timeout(wait, started_rx.recv()).await;
    assert_eq!(started.expect("pass started"), Some(true));

    let admission = ctx.begin_operation_admission();
    assert!(admission.is_some(), "the pass must not hold up a build");
    arrived_tx.send(()).expect("resume");
    let answer = tokio::time::timeout(wait, answer_rx.recv()).await;
    assert_eq!(
        answer.expect("pass resumed"),
        Some(false),
        "a busy daemon must end the pass before its next eviction"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_or_already_attempted_pass_does_not_start() {
    let ctx = ctx();
    let mut disabled = IdleGc::new(false);
    disabled.start(&ctx, |_| unreachable!("disabled"));
    assert!(!disabled.running.load(Ordering::Acquire));

    let mut once = IdleGc::new(true);
    once.attempted = true;
    once.start(&ctx, |_| unreachable!("already attempted"));
    assert!(!once.running.load(Ordering::Acquire));
}
