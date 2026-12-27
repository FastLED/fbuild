macro_rules! report {
    ($value:expr) => {
        println!("{}", $value)
    };
}

fn main() {
    println!("out");
    eprintln!("err {}", 1);
    print!("out");
    eprint!("err");
    report!(1);
}

// Test code is exempt.
mod probe_tests {
    #[allow(dead_code)]
    fn prints() {
        println!("out");
    }
}
