// FastLED/fbuild#2539: a raw `serialport` call and type outside `fbuild-serial`,
// against the real crate.
fn describe(port: &serialport::SerialPortInfo) -> String {
    port.port_name.clone()
}

fn main() {
    let _ = describe;
    let _ = serialport::new("/dev/null", 115_200);
}
