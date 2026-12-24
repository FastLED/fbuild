// Production-scope fixture (FastLED/fbuild#2539): a `OnceLock::set` install
// site outside a binary entry point, where an earlier reader may already have
// populated the lock (FastLED/fbuild#840).
use std::sync::OnceLock;

static MODE: OnceLock<u8> = OnceLock::new();

fn install() {
    let _ = MODE.set(1);
}

fn main() {
    install();
}
