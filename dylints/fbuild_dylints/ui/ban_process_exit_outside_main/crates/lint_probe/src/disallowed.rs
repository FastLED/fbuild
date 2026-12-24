// Production-scope fixture (FastLED/fbuild#2539): a non-`main` function that
// hard-exits the process instead of returning an error.
fn bail() {
    std::process::exit(3);
}

fn main() {
    bail();
}
