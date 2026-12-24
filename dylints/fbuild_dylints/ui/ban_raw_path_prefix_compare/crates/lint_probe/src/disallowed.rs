// Production-scope fixture (FastLED/fbuild#2539): a raw `Path::starts_with`
// prefix comparison, which compares component strings instead of components.
use std::path::Path;

fn is_under(child: &Path) -> bool {
    Path::new("/opt/fbuild/project").starts_with(child)
}

fn main() {
    let _ = is_under(Path::new("/opt/fbuild"));
}
