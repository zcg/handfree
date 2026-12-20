//! The image on the system clipboard as PNG bytes, or `None` when there is none.
//!
//! Each platform reaches its own clipboard tool: PowerShell on Windows, `wl-paste` on Wayland and `xclip` on X11,
//! the same three FreeHand's `inputs.py` uses. Bytes rather than a path, so the caller has nothing to clean up.

/// What the paste key found on the clipboard.
pub enum Clipboard {
    /// Files copied in a file manager, in the order the clipboard lists them.
    Files(Vec<String>),
    Text(String),
    None,
}

/// The clipboard for the paste key: copied files first (a screenshot copied as a file is an attachment, not a
/// sentence of file names), then its text, then nothing. Native Win32 reads answer without a process; PowerShell
/// is the fallback when the clipboard cannot be opened natively or after the native answer is empty and unreadable.
#[cfg(windows)]
pub fn read_clipboard() -> Clipboard {
    match super::clipboard_win::read() {
        Ok(answer) => answer,
        Err(()) => read_clipboard_powershell(),
    }
}

#[cfg(windows)]
fn read_clipboard_powershell() -> Clipboard {
    use std::process::{Command, Stdio};

    // One run for both answers. `Get-Clipboard -Raw` on copied files hands back bare names, which would be
    // pasted as a line of file names instead of the files themselves.
    let script = r#"$ErrorActionPreference='SilentlyContinue'
$out = [Console]::OpenStandardOutput()
$files = Get-Clipboard -Format FileDropList
if ($null -ne $files -and $files.Count -gt 0) {
  $head = [System.Text.Encoding]::UTF8.GetBytes('F' + [char]10)
  $out.Write($head, 0, $head.Length)
  foreach ($f in $files) {
    $line = [System.Text.Encoding]::UTF8.GetBytes([string]$f.FullName + [char]10)
    $out.Write($line, 0, $line.Length)
  }
} else {
  $t = Get-Clipboard -Raw
  if ($null -ne $t) {
    $bytes = [System.Text.Encoding]::UTF8.GetBytes('T' + [char]10 + [string]$t)
    $out.Write($bytes, 0, $bytes.Length)
  }
}"#;
    let mut command = Command::new("powershell");
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            script,
        ])
        .stdin(Stdio::null());
    match parse_clipboard(run_bounded(command, std::time::Duration::from_secs(5))) {
        // An older PowerShell may not know the file format at all: the plain text read still answers.
        Clipboard::None => match read_clipboard_text() {
            Some(text) if !text.trim().is_empty() => Clipboard::Text(text),
            _ => Clipboard::None,
        },
        answer => answer,
    }
}

/// The clipboard for the paste key on Wayland or X11: `text/uri-list` names copied files, plain text is text.
#[cfg(unix)]
pub fn read_clipboard() -> Clipboard {
    use std::process::{Command, Stdio};

    let mut command = Command::new("wl-paste");
    command
        .args(["--type", "text/uri-list"])
        .stdin(Stdio::null());
    if let Some(bytes) = run_bounded(command, std::time::Duration::from_secs(2))
        && let Some(files) = uri_list_files(&bytes)
    {
        return Clipboard::Files(files);
    }
    let mut command = Command::new("xclip");
    command
        .args(["-selection", "clipboard", "-t", "text/uri-list", "-o"])
        .stdin(Stdio::null());
    if let Some(bytes) = run_bounded(command, std::time::Duration::from_secs(2))
        && let Some(files) = uri_list_files(&bytes)
    {
        return Clipboard::Files(files);
    }
    match read_clipboard_text() {
        Some(text) if !text.trim().is_empty() => Clipboard::Text(text),
        _ => Clipboard::None,
    }
}

/// `file://` lines as paths; `None` when the list is empty or names anything else.
#[cfg(unix)]
fn uri_list_files(bytes: &[u8]) -> Option<Vec<String>> {
    let text = String::from_utf8_lossy(bytes);
    let files: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.strip_prefix("file://"))
        .map(|path| {
            let path = path.split_once('\n').map_or(path, |(p, _)| p);
            percent_decode(path)
        })
        .collect();
    let named = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .count();
    (named > 0 && files.len() == named).then_some(files)
}

#[cfg(unix)]
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(value) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `F`-or-`T` answer the Windows script writes: the files it names, or the text.
#[cfg(windows)]
fn parse_clipboard(bytes: Option<Vec<u8>>) -> Clipboard {
    let Some(bytes) = bytes else {
        return Clipboard::None;
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let Some((kind, rest)) = text.split_once('\n') else {
        return Clipboard::None;
    };
    match kind.trim_end_matches('\r') {
        "F" => {
            let files: Vec<String> = rest
                .lines()
                .map(|line| line.trim_end_matches('\r').to_string())
                .filter(|line| !line.is_empty())
                .collect();
            if files.is_empty() {
                Clipboard::None
            } else {
                Clipboard::Files(files)
            }
        }
        "T" => {
            let text = rest.replace("\r\n", "\n").replace('\r', "\n");
            if text.trim().is_empty() {
                Clipboard::None
            } else {
                Clipboard::Text(text)
            }
        }
        _ => Clipboard::None,
    }
}

/// The image on the clipboard as PNG bytes, or `None` when there is none or it cannot be read.
#[cfg(windows)]
pub fn read_clipboard_image() -> Option<Vec<u8>> {
    match super::clipboard_win::image() {
        Ok(answer) => answer,
        Err(()) => read_clipboard_image_powershell(),
    }
}

#[cfg(windows)]
fn read_clipboard_image_powershell() -> Option<Vec<u8>> {
    use std::process::{Command, Stdio};

    // `Get-Clipboard -Format Image` hands back a .NET image, which has to be written out to be read as bytes.
    let script = r#"$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $img) { exit 1 }
$tmp = [System.IO.Path]::GetTempFileName() + '.png'
$img.Save($tmp, [System.Drawing.Imaging.ImageFormat]::Png)
[Console]::Out.Write($tmp)"#;

    let mut command = Command::new("powershell");
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let out = command.output().ok()?;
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
/// comes back for that. Native UTF-16 is read directly; PowerShell writes UTF-8 as the fallback.
#[cfg(windows)]
pub fn read_clipboard_text() -> Option<String> {
    match super::clipboard_win::text() {
        Ok(answer) => answer,
        Err(()) => read_clipboard_text_powershell(),
    }
}

#[cfg(windows)]
fn read_clipboard_text_powershell() -> Option<String> {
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
        if let Some(bytes) = run_bounded(command, std::time::Duration::from_secs(2))
            && let Ok(text) = String::from_utf8(bytes)
        {
            return Some(text.replace("\r\n", "\n").replace('\r', "\n"));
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

#[cfg(all(test, windows))]
mod clipboard_tests {
    use super::*;

    #[test]
    fn the_scripts_answer_is_files_or_text() {
        let files = parse_clipboard(Some(
            b"F
C:/a/1.png
C:/b/2.png
"
            .to_vec(),
        ));
        match files {
            Clipboard::Files(paths) => assert_eq!(paths, ["C:/a/1.png", "C:/b/2.png"]),
            _ => panic!("two files"),
        }
        match parse_clipboard(Some(
            b"T
first
second"
                .to_vec(),
        )) {
            Clipboard::Text(text) => assert_eq!(
                text,
                "first
second"
            ),
            _ => panic!("text"),
        }
        // A blank clipboard is nothing, not an empty paste.
        assert!(matches!(
            parse_clipboard(Some(
                b"T
  
"
                .to_vec()
            )),
            Clipboard::None
        ));
        assert!(matches!(parse_clipboard(None), Clipboard::None));
    }
}
