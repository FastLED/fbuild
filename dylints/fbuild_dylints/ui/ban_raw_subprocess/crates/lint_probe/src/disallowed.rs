// Production-scope fixture (FastLED/fbuild#2539): a raw `Command::output()`
// launch in `crates/*/src/`. Every child process must go through
// `fbuild_core::subprocess::run_command` or a `platform::process` wrapper.
fn drain() {
    let mut cmd = std::process::Command::new("true");
    let _ = cmd.output();
}

fn main() {
    drain();
}
