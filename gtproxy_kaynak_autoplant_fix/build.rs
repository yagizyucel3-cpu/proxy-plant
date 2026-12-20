// Copies the seller's public licence key (license_pub.txt in the project folder,
// made by `gtkeygen init`) into the build, so the program can check keys.
// Without the file the program builds but refuses every key ("NONE").
use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=license_pub.txt");
    let text = fs::read_to_string("license_pub.txt").map(|s| s.trim().to_string()).unwrap_or_default();
    let text = if text.is_empty() { "NONE".to_string() } else { text };
    let out = Path::new(&env::var("OUT_DIR").expect("OUT_DIR")).join("license_pub.txt");
    if fs::read_to_string(&out).ok().as_deref() != Some(text.as_str()) {
        fs::write(&out, text).expect("cannot write license_pub.txt");
    }
}
