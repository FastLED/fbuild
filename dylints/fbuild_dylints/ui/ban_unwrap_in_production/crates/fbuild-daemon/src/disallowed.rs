// Production-scope fixture (FastLED/fbuild#2539): `.unwrap()` in daemon
// production code -- a panic instead of a structured error.
fn main() {
    let missing: Option<u32> = None;
    missing.unwrap();
}
