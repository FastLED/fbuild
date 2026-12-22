// Production-scope fixture (FastLED/fbuild#2539): raw `std::fs::canonicalize`
// in a `crates/<crate>/src/` file. The path matters -- the lint only judges
// production sources, so the fixture lives under a nested `crates/` directory.
fn main() {
    let _resolved = std::fs::canonicalize("../tmp");
}
