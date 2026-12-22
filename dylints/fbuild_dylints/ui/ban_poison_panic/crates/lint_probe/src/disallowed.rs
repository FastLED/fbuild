// Production-scope fixture (FastLED/fbuild#2539): a `LockResult::unwrap()` in a
// `crates/<crate>/src/` file. The path matters -- the lint only judges
// production sources, so the fixture lives under a nested `crates/` directory.
use std::sync::Mutex;

fn main() {
    let mutex = Mutex::new(0);
    let _guard = mutex.lock().unwrap();
}
