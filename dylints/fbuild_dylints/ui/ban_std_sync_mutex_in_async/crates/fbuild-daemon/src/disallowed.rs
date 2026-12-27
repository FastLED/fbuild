use std::sync::{Mutex, RwLock};

#[allow(dead_code)]
struct State {
    lock: Mutex<u32>,
    shared: std::sync::RwLock<u32>,
}

fn main() {
    let _ = Mutex::new(0);
    let _ = RwLock::new(0);
}

// Test code is exempt.
mod probe_tests {
    #[allow(dead_code)]
    struct State(std::sync::Mutex<u32>);
}
