//! The image on the system clipboard as PNG bytes, or `None` when there is none.
//!
//! Each platform reaches its own clipboard tool: PowerShell on Windows, `wl-paste` on Wayland and `xclip` on X11,
//! the same three FreeHand's `inputs.py` uses. Bytes rather than a path, so the caller has nothing to clean up.

/// The image on the clipboard as PNG bytes, or `None` when there is none or it cannot be read.
#[cfg(windows)]
pub fn read_clipboard_image() -> Option<Vec<u8>> {
    use std::process::{Command, Stdio};

    // `Get-Clipboard -Format Image` hands back a .NET image, which has to be written out to be read as bytes.
    let script = r#"$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $img) { exit 1 }
$tmp = [System.IO.Path]::GetTempFileName() + '.png'
$img.Save($tmp, [System.Drawing.Imaging.ImageFormat]::Png)
[Console]::Out.Write($tmp)"#;

    let out = Command::new("powershell")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path.is_empty() {
        return None;
    }
    let bytes = std::fs::read(&path).ok();
    let _ = std::fs::remove_file(&path);
    let bytes = bytes?;
    // A clipboard image is always a real PNG; anything else is not what was asked for.
    bytes.starts_with(b"\x89PNG\r\n\x1a\n").then_some(bytes)
}

/// The image on the clipboard as PNG bytes, or `None` when there is none or it cannot be read.
#[cfg(unix)]
pub fn read_clipboard_image() -> Option<Vec<u8>> {
    use std::process::{Command, Stdio};

    // Wayland first where it is the session, then X11: a tool that is not installed simply does not answer.
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let candidates: &[(&str, &[&str])] = if wayland {
        &[
            ("wl-paste", &["--type", "image/png"]),
            (
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"],
            ),
        ]
    } else {
        &[
            (
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"],
            ),
            ("wl-paste", &["--type", "image/png"]),
        ]
    };
    for (program, args) in candidates {
        let Ok(out) = Command::new(program)
            .args(*args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if out.status.success() && out.stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(out.stdout);
        }
    }
    None
}

/// The clipboard's text, or `None` when there is none or it cannot be read in time.
///
/// A terminal can hand a program its own clipboard protocol packets instead of the text; the caller checks what
/// comes back for that. PowerShell writes UTF-8 directly so Chinese survives the pipe.
#[cfg(windows)]
pub fn read_clipboard_text() -> Option<String> {
    use std::process::{Command, Stdio};
    let script = r#"$ErrorActionPreference='Stop'
$t = Get-Clipboard -Raw
if ($null -ne $t) {
  $bytes = [System.Text.Encoding]::UTF8.GetBytes([string]$t)
  $out = [Console]::OpenStandardOutput()
  $out.Write($bytes, 0, $bytes.Length)
  $out.Flush()
}"#;
    let mut command = Command::new("powershell");
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .stdin(Stdio::null());
    let bytes = run_bounded(command, std::time::Duration::from_secs(4))?;
    let text = String::from_utf8(bytes).ok()?;
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// The clipboard's text on Wayland or X11, with the same bounded wait.
#[cfg(unix)]
pub fn read_clipboard_text() -> Option<String> {
    use std::process::{Command, Stdio};
    let candidates: &[(&str, &[&str])] = &[
        ("wl-paste", &["--no-newline"]),
        ("xclip", &["-selection", "clipboard", "-o"]),
    ];
    for (program, args) in candidates {
        let mut command = Command::new(program);
        command.args(*args).stdin(Stdio::null());
        if let Some(bytes) = run_bounded(command, std::time::Duration::from_secs(2)) {
            if let Ok(text) = String::from_utf8(bytes) {
                return Some(text.replace("\r\n", "\n").replace('\r', "\n"));
            }
        }
    }
    None
}

/// Runs a clipboard tool with a reader thread (so a large answer cannot fill the pipe and block the child), and
/// kills it if it does not finish in time.
#[cfg(any(windows, unix))]
fn run_bounded(
    mut command: std::process::Command,
    timeout: std::time::Duration,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().ok()?;
                return status.success().then_some(out);
            }
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;

    /// Reading the clipboard either yields a real PNG or nothing; it must never yield a truncated or non-PNG file.
    #[test]
    fn a_clipboard_image_is_a_png_or_nothing() {
        match read_clipboard_image() {
            Some(bytes) => {
                assert!(
                    bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "a clipboard image is a PNG"
                );
                assert!(bytes.len() > 8, "a PNG has a body");
                eprintln!("CLIPTEST got {} bytes of PNG", bytes.len());
            }
            None => eprintln!("CLIPTEST no image on the clipboard (or unreadable)"),
        }
    }
}
