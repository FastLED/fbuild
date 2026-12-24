// Production-scope fixture (FastLED/fbuild#2539): the
// `OpenOptions::create_new(true)` rename-or-fail lock-file pattern.
use std::path::Path;

fn claim(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().create_new(true).open(path)
}

fn main() {
    let _ = claim(Path::new("/opt/fbuild/fixture.lock"));
}
