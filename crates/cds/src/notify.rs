//! macOS notifications through osascript, which needs no app bundle.

use std::process::{Command, Stdio};

pub fn show(title: &str, text: &str) {
    let script = format!("display notification {} with title {}", quote(text), quote(title));
    let spawned = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    // Reap it off the runtime; osascript returns in well under a second.
    if let Ok(mut child) = spawned {
        std::thread::spawn(move || child.wait());
    }
}

/// An AppleScript string literal.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    #[test]
    fn quote_escapes() {
        assert_eq!(super::quote(r#"Ana's "Tab" \ 1"#), r#""Ana's \"Tab\" \\ 1""#);
    }
}
