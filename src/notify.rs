//! Desktop system notifications on macOS and Linux.

use std::process::{Command, Stdio};

/// Posts a system notification using osascript on macOS or notify-send on Linux.
pub fn post(title: &str, body: &str, subtitle: Option<&str>) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let script = r#"on run argv
  set nTitle to item 1 of argv
  set nBody to item 2 of argv
  set nSub to item 3 of argv
  if nSub is not "" then
    display notification nBody with title nTitle subtitle nSub
  else
    display notification nBody with title nTitle
  end if
end run"#;
        let out = Command::new("osascript")
            .args(["-e", script, "--", title, body, subtitle.unwrap_or("")])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("osascript failed: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    } else {
        let full_body = match subtitle {
            Some(sub) if !sub.is_empty() => format!("{sub}\n{body}"),
            _ => body.to_string(),
        };
        let out = Command::new("notify-send")
            .args([title, &full_body])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("notify-send failed: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
}
