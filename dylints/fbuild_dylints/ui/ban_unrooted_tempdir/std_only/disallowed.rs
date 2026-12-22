// UI case (FastLED/fbuild#2539): the std half of this lint. It sits in its own
// directory so the sibling `tempfile` fixtures in `../` (which need an
// external crate `compiletest` cannot link) are not part of this case.
fn main() {
    let _scratch = std::env::temp_dir();
}
