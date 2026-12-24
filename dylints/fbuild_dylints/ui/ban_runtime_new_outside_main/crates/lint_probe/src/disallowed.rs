// FastLED/fbuild#2539: each runtime constructor the lint names, outside an entry
// point, against the real `tokio`.
fn runtimes() {
    let _ = tokio::runtime::Runtime::new();
    let _ = tokio::runtime::Builder::new_current_thread();
    let _ = tokio::runtime::Builder::new_multi_thread();
}

fn main() {
    runtimes();
}
