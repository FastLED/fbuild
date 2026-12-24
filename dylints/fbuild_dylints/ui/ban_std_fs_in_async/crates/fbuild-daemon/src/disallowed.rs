// Production-scope fixture (FastLED/fbuild#2539): a blocking `std::fs` call in
// daemon production code, where async is the convention.
fn slurp() -> std::io::Result<String> {
    std::fs::read_to_string("config.yaml")
}

fn main() {
    let _ = slurp();
}
