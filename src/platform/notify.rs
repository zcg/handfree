//! Desktop notifications when a turn finishes: a Windows tray balloon (which Windows 10/11 shows as a system
//! notification in Action Center) and a system sound, with notify-send / osascript on Unix. Best effort: a
//! notification that cannot be shown never fails the turn.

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
