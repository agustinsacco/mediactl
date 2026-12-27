use std::process::Command;

#[test]
fn prints_its_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_mediactl"))
        .arg("--version")
        .output()
        .expect("the binary runs");
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.trim(), concat!("mediactl ", env!("CARGO_PKG_VERSION")));
}
