// FastLED/fbuild#2539: every constructor the lint names, against the real `reqwest`.
fn clients() {
    let _ = reqwest::Client::new();
    let _ = reqwest::ClientBuilder::new();
    let _ = reqwest::get("http://localhost");
    let _ = reqwest::blocking::Client::new();
    let _ = reqwest::blocking::ClientBuilder::new();
    let _ = reqwest::blocking::get("http://localhost");
}

fn main() {
    clients();
}

// Control: test code may build its own client.
#[cfg(any(test, not(test)))]
mod tests {
    pub fn local_client() {
        let _ = reqwest::Client::new();
    }
}
