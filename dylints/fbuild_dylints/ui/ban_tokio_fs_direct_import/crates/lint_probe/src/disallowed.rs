// FastLED/fbuild#2539: direct and list imports of the real `tokio::fs`.
use tokio::fs;
use tokio::{fs::File, time::Instant};

fn main() {
    let _ = fs::read("config.yaml");
    let _ = File::open("config.yaml");
    let _ = Instant::now();
}
