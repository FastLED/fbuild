// Production-scope fixture (FastLED/fbuild#2539): a `std::env::set_var` in a
// non-entry-point module. Mutating the environment after import is the
// order-of-init bug class this lint bans; `main.rs` / `src/bin/**` are exempt,
// which is why the fixture is a plain module file.
fn configure() {
    std::env::set_var("FBUILD_FIXTURE_MODE", "1");
}

fn main() {
    configure();
}
