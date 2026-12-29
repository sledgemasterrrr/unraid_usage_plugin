//! Whatever we are started with, nothing may be written into a file we were handed.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::process::{Command, Stdio};

#[test]
fn a_wrong_argument_writes_into_no_file() {
    let path = std::env::temp_dir().join(format!("usagelens-args-{}", std::process::id()));
    std::fs::write(&path, "precious").unwrap();
    let file = || {
        let file = std::fs::OpenOptions::new().append(true).open(&path);
        Stdio::from(file.unwrap())
    };
    for arguments in [&["--typo"][..], &["--data"], &["--data", "/nowhere"]] {
        let status = Command::new(env!("CARGO_BIN_EXE_usagelensd"))
            .args(arguments)
            .stdout(file())
            .stderr(file())
            .status()
            .unwrap();
        assert!(!status.success());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "precious");
    }
    // A terminal or pipe does get the message.
    let out = Command::new(env!("CARGO_BIN_EXE_usagelensd"))
        .arg("--typo")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage:"));
    std::fs::remove_file(&path).unwrap();
}
