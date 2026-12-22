// Production-scope fixture (FastLED/fbuild#2539): `std::sync::mpsc` in a
// `crates/<crate>/src/` file. The path matters -- the lint only judges
// production sources, so the fixture lives under a nested `crates/` directory.
fn main() {
    let (sender, _receiver) = std::sync::mpsc::channel();
    sender.send(0).unwrap();
}
