//! Desktop notifications when a turn finishes: a Windows tray balloon (which Windows 10/11 shows as a system
//! notification in Action Center) and a system sound, with notify-send / osascript on Unix. Best effort: a
//! notification that cannot be shown never fails the turn.

/// How a terminal is told about a finished turn. Codex and Grok use the same three OSC families, falling back
/// to the terminal bell where the terminal has no notification protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Bel,
    Osc9,
    Osc777,
    Osc99,
}

fn env_nonempty(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// The notification protocol this terminal understands, from the environment.
pub fn detect_protocol() -> Protocol {
    let var = |name: &str| std::env::var(name).unwrap_or_default().to_ascii_lowercase();
    let program = var("TERM_PROGRAM");
    let term = var("TERM");
    if env_nonempty("ZELLIJ") {
        return Protocol::Bel;
    }
    if env_nonempty("GHOSTTY_RESOURCES_DIR") || program == "ghostty" || term == "xterm-ghostty" {
        return Protocol::Osc777;
    }
    if program == "rex"
        || term == "xterm-rex"
        || env_nonempty("REX_SERVER")
        || env_nonempty("REX_BLOCK")
    {
        return Protocol::Osc9;
    }
    if env_nonempty("WEZTERM_VERSION")
        || program == "wezterm"
        || matches!(term.as_str(), "wezterm" | "wezterm-mux")
    {
        return Protocol::Osc9;
    }
    if env_nonempty("ITERM_SESSION_ID")
        || program == "iterm.app"
        || program == "iterm2"
        || program == "iterm"
    {
        return Protocol::Osc9;
    }
    if env_nonempty("KITTY_WINDOW_ID") || program == "kitty" || term.contains("kitty") {
        return Protocol::Osc99;
    }
    if matches!(program.as_str(), "warp" | "warpterminal") {
        return Protocol::Osc9;
    }
    if matches!(
        program.as_str(),
        "vte" | "gnome-terminal" | "terminator" | "foot" | "rio"
    ) || term == "foot"
    {
        return Protocol::Osc777;
    }
    Protocol::Bel
}

/// The protocol chosen by the `notify` setting (`off`, `bell`, `system`/`auto`, or an explicit `osc9`, `osc777`,
/// `osc99`), or None when notifications are off.
pub fn protocol_for(mode: &str) -> Option<Protocol> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => None,
        "bell" | "bel" => Some(Protocol::Bel),
        "osc9" => Some(Protocol::Osc9),
        "osc777" => Some(Protocol::Osc777),
        "osc99" => Some(Protocol::Osc99),
        _ => Some(detect_protocol()),
    }
}

fn clean_notice(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect()
}

/// The exact bytes for a notification under `protocol`, with the title folded into body-only protocols.
pub fn sequence(protocol: Protocol, title: &str, body: &str) -> String {
    let title = clean_notice(title, 120);
    let body = clean_notice(body, 2000);
    match protocol {
        Protocol::Osc9 => format!("\x1b]9;{body} \u{b7} {title}\x07"),
        Protocol::Osc99 => format!("\x1b]99;i=handfree;{body} \u{b7} {title}\x1b\\"),
        Protocol::Osc777 => format!("\x1b]777;notify;{title};{body}\x1b\\"),
        Protocol::Bel => "\x07".to_string(),
    }
}

/// Under tmux the escape must be sent through DCS passthrough for the outer terminal to see it.
fn through_tmux(sequence: &str) -> String {
    if env_nonempty("TMUX") {
        format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b"))
    } else {
        sequence.to_string()
    }
}

/// Notify through the terminal itself (no hidden window, no tray icon). Returns false when notifications are off
/// or the bytes could not be written.
pub fn terminal_notify(title: &str, body: &str, mode: &str) -> bool {
    let Some(protocol) = protocol_for(mode) else {
        return false;
    };
    let raw = sequence(protocol, title, body);
    let out = if protocol == Protocol::Bel {
        raw
    } else {
        through_tmux(&raw)
    };
    use std::io::Write;
    let mut stdout = std::io::stdout();
    stdout
        .write_all(out.as_bytes())
        .and_then(|_| stdout.flush())
        .is_ok()
}

/// Shows a system notification. Returns false when the platform has no way to show one.
pub fn notify(title: &str, body: &str) -> bool {
    #[cfg(windows)]
    {
        win_notify::notify(title, body)
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display notification {} with title {}",
            applescript_string(body),
            applescript_string(title)
        );
        std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("notify-send")
            .arg(title)
            .arg(body)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }
}

#[cfg(target_os = "macos")]
fn applescript_string(text: &str) -> String {
    let quote = char::from(34);
    let backslash = char::from(92);
    let mut out = String::new();
    out.push(quote);
    for ch in text.chars() {
        if ch == quote || ch == backslash {
            out.push(backslash);
        }
        out.push(ch);
    }
    out.push(quote);
    out
}

/// Whether this process owns the foreground window (so the person is looking at it). On Unix, true: there is
/// no cheap check, and a notification for a focused terminal is merely redundant.
pub fn foreground_owned() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_null() {
            return false;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
            pid == GetCurrentProcessId()
        }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Whether the foreground window belongs to this terminal (a terminal host or the console itself), so the
/// person is likely looking at the session. On Unix, true: no cheap check exists, and a notification for a
/// focused terminal is merely redundant.
pub fn foreground_is_terminal() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Console::GetConsoleWindow;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.is_null() {
            return false;
        }
        let console = unsafe { GetConsoleWindow() };
        if !console.is_null() && foreground == console {
            return true;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(foreground, &mut pid);
        }
        if pid == 0 {
            return false;
        }
        if pid == unsafe { GetCurrentProcessId() } {
            return true;
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return false;
        }
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len) };
        unsafe {
            CloseHandle(process);
        }
        if ok == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        let name = path
            .rsplit(|c| c == '/' || c == char::from(92))
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(
            name.as_str(),
            "windowsterminal.exe"
                | "conhost.exe"
                | "openconsole.exe"
                | "mintty.exe"
                | "alacritty.exe"
                | "wezterm-gui.exe"
                | "wezterm.exe"
                | "tabby.exe"
                | "hyper.exe"
                | "kitty.exe"
                | "powershell.exe"
                | "pwsh.exe"
                | "cmd.exe"
                | "code.exe"
                | "cursor.exe"
                | "windsurf.exe"
                | "idea64.exe"
                | "goland64.exe"
                | "rustrover64.exe"
                | "wt.exe"
        )
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Registers the process identity used for system notifications (Windows AppUserModelID; a no-op elsewhere).
pub fn register_identity() {
    #[cfg(windows)]
    {
        win_notify::register_identity();
    }
}

/// Plays the system's information sound.
pub fn beep() {
    #[cfg(windows)]
    {
        win_notify::beep();
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        let _ = std::io::stdout().write_all(b"\x07");
        let _ = std::io::stdout().flush();
    }
}

#[cfg(windows)]
mod win_notify {
    use std::sync::{Mutex, OnceLock, mpsc};
    use windows_sys::Win32::Foundation::{HINSTANCE, HWND};
    use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, IDI_APPLICATION,
        LoadIconW, MB_ICONINFORMATION, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW,
        TranslateMessage, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };

    struct Request {
        title: String,
        body: String,
    }

    static CHANNEL: OnceLock<Mutex<Option<mpsc::Sender<Request>>>> = OnceLock::new();

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn start() -> Option<mpsc::Sender<Request>> {
        let (tx, rx) = mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("handfree-notify".into())
            .spawn(move || unsafe {
                let hinstance: HINSTANCE = GetModuleHandleW(std::ptr::null());
                let class = wide("HandFreeNotifyWindow");
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(wndproc),
                    hInstance: hinstance,
                    lpszClassName: class.as_ptr(),
                    ..Default::default()
                };
                RegisterClassExW(&wc);
                // A tool window without activation: invisible and never an entry in the taskbar.
                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class.as_ptr(),
                    class.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinstance,
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    return;
                }
                let mut data: NOTIFYICONDATAW = std::mem::zeroed();
                data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                data.hWnd = hwnd;
                data.uID = 1;
                data.uFlags = NIF_ICON | NIF_TIP;
                data.hIcon = LoadIconW(hinstance, IDI_APPLICATION);
                let tip = wide("Freehand");
                for (slot, ch) in data.szTip.iter_mut().zip(tip.iter()) {
                    *slot = *ch;
                }
                let mut shown = false;
                let mut shown_at = std::time::Instant::now();
                loop {
                    let mut msg: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    match rx.recv_timeout(std::time::Duration::from_millis(250)) {
                        Ok(request) => {
                            if !shown {
                                if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                                    break;
                                }
                                shown = true;
                            }
                            let mut info = data;
                            info.uFlags = NIF_INFO;
                            info.dwInfoFlags = NIIF_INFO;
                            let title = wide(&request.title);
                            let body = wide(&request.body);
                            for (slot, ch) in info.szInfoTitle.iter_mut().zip(title.iter()) {
                                *slot = *ch;
                            }
                            for (slot, ch) in info.szInfo.iter_mut().zip(body.iter()) {
                                *slot = *ch;
                            }
                            Shell_NotifyIconW(NIM_MODIFY, &info);
                            shown_at = std::time::Instant::now();
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // Balloons stay in Action Center on their own; the tray icon is only needed while it
                            // is being shown, and must never linger as an unclickable icon.
                            if shown && shown_at.elapsed() > std::time::Duration::from_secs(10) {
                                Shell_NotifyIconW(NIM_DELETE, &data);
                                shown = false;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if shown {
                    Shell_NotifyIconW(NIM_DELETE, &data);
                }
                DestroyWindow(hwnd);
            })
            .ok()?;
        Some(tx)
    }

    /// Registers this process under its own AppUserModelID so notifications group under "Freehand" in Action
    /// Center instead of under the host (python, terminal). Unpackaged apps must do this themselves; without it
    /// the shell ignores or misattributes their notifications.
    pub fn register_identity() {
        const APP_ID: &str = "Freehand.HandFree.Desktop";
        let wide: Vec<u16> = APP_ID.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
        }
    }

    pub fn notify(title: &str, body: &str) -> bool {
        register_identity();
        let sender = CHANNEL
            .get_or_init(|| Mutex::new(start()))
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        match sender {
            Some(sender) => sender
                .send(Request {
                    title: title.chars().take(60).collect(),
                    body: body.chars().take(240).collect(),
                })
                .is_ok(),
            None => false,
        }
    }

    pub fn beep() {
        unsafe {
            MessageBeep(MB_ICONINFORMATION);
        }
    }
}

#[cfg(test)]
mod terminal_protocol_tests {
    use super::*;

    #[test]
    fn notification_sequences_follow_codex_and_grok_protocols() {
        assert_eq!(sequence(Protocol::Bel, "t", "b"), "\x07");
        assert_eq!(
            sequence(Protocol::Osc9, "title", "body"),
            "\x1b]9;body · title\x07"
        );
        assert_eq!(
            sequence(Protocol::Osc99, "title", "body"),
            "\x1b]99;i=handfree;body · title\x1b\\"
        );
        assert_eq!(
            sequence(Protocol::Osc777, "title", "body"),
            "\x1b]777;notify;title;body\x1b\\"
        );
    }

    #[test]
    fn controls_cannot_end_a_notification_sequence_early() {
        assert_eq!(
            sequence(Protocol::Osc9, "ti\x1btle", "bo\x07dy\u{9c}"),
            "\x1b]9;body · title\x07"
        );
        assert_eq!(
            sequence(Protocol::Osc777, "title", "a;b\x1bc"),
            "\x1b]777;notify;title;a;bc\x1b\\"
        );
    }

    #[test]
    fn explicit_notify_modes_select_their_protocol_and_off_is_none() {
        assert_eq!(protocol_for("off"), None);
        assert_eq!(protocol_for("bell"), Some(Protocol::Bel));
        assert_eq!(protocol_for("OSC9"), Some(Protocol::Osc9));
        assert_eq!(protocol_for("osc777"), Some(Protocol::Osc777));
        assert_eq!(protocol_for("osc99"), Some(Protocol::Osc99));
    }
}
