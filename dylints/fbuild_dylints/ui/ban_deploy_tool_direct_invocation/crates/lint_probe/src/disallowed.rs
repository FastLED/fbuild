// Production-scope fixture (FastLED/fbuild#2539): `Command::new("esptool")`
// outside `crates/fbuild-deploy/`, which bypasses the fbuild deploy contract.
fn flash() {
    let _child = std::process::Command::new("esptool");
}

fn main() {
    flash();
}
