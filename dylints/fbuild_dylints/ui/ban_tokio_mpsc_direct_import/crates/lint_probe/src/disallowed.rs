// FastLED/fbuild#2539: module, item and grouped imports of the real `tokio::sync::mpsc`.
use tokio::sync::mpsc;
use tokio::sync::{mpsc::Sender, oneshot};

fn send(_: Sender<u8>, _: oneshot::Sender<u8>) {}

fn main() {
    let (tx, _rx) = mpsc::channel(1);
    send(tx, oneshot::channel().0);
}
