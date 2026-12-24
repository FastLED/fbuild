use std::thread::sleep;
use std::time::Duration;

fn main() {
    std::thread::sleep(Duration::from_millis(1));
    sleep(Duration::from_millis(1));
    let sleeper: fn(Duration) = std::thread::sleep;
    sleeper(Duration::from_millis(1));
}

// Test code is exempt.
mod probe_tests {
    #[allow(dead_code)]
    fn waits() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
