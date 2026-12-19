//! Optional system sleep inhibition: `/prevent-sleep off|working|always`.
//!
//! The setting lives in `config.json` (`prevent_sleep`). One guard is owned by the terminal session: on Windows it
//! uses `SetThreadExecutionState` on the main thread, on Linux `systemd-inhibit ... cat`, on macOS `caffeinate`.
//! A failing helper is reported once and retried on the next busy change.
use crate::settings;
use serde_json::{Value, json};

pub const MODES: [&str; 3] = ["off", "working", "always"];
const KEY: &str = "prevent_sleep";

pub struct PreventSleep {
    mode: &'static str,
    guard: Option<platform::Guard>,
    failed: bool,
}

impl PreventSleep {
    pub fn load() -> Self {
        let mode = settings::load_settings()
            .get(KEY)
            .and_then(Value::as_str)
            .and_then(|value| MODES.iter().copied().find(|m| *m == value))
            .unwrap_or("off");
        Self {
            mode,
            guard: None,
            failed: false,
        }
    }

    #[allow(dead_code)]
    pub fn mode(&self) -> &'static str {
        self.mode
    }

    fn requested(&self, working: bool) -> bool {
        self.mode == "always" || (self.mode == "working" && working)
    }

    /// Handles `/prevent-sleep [off|working|always|status]`: persists the mode and reports the new state.
    pub fn command(&mut self, arg: &str) -> Result<String, String> {
        let arg = arg.trim();
        if matches!(arg, "" | "status") {
            let status = if self.failed {
                "unavailable"
            } else if self.guard.is_some() {
                "active"
            } else {
                "inactive"
            };
            return Ok(format!("Prevent sleep: {} · {status}", self.mode));
        }
        let mode = MODES
            .iter()
            .copied()
            .find(|m| *m == arg)
            .ok_or_else(|| "Use /prevent-sleep off|working|always|status".to_string())?;
        settings::save_setting(KEY, json!(mode))?;
        self.mode = mode;
        self.failed = false;
        Ok(format!("Prevent sleep: {arg}"))
    }

    /// Applies the mode for the current busy state. Returns an error only when a helper fails (reported once).
    pub fn update(&mut self, working: bool) -> Result<(), String> {
        if !self.requested(working) {
            self.failed = false;
            if let Some(mut guard) = self.guard.take() {
                guard.check()?;
            }
            return Ok(());
        }
        if self.failed {
            return Ok(());
        }
        let result = match &mut self.guard {
            Some(guard) => guard.check(),
            None => platform::Guard::acquire().map(|guard| self.guard = Some(guard)),
        };
        if result.is_err() {
            self.guard = None;
            self.failed = true;
        }
        result
    }
}

#[cfg(windows)]
mod platform {
    use std::marker::PhantomData;
    use std::rc::Rc;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    const CONTINUOUS: u32 = 0x8000_0000;
    const SYSTEM_REQUIRED: u32 = 1;

    // Execution state belongs to the calling thread; the guard is held on the terminal's main thread.
    pub struct Guard(PhantomData<Rc<()>>);

    impl Guard {
        pub fn acquire() -> Result<Self, String> {
            // SAFETY: only documented flags are passed; no pointers cross the ABI.
            let previous = unsafe { SetThreadExecutionState(CONTINUOUS | SYSTEM_REQUIRED) };
            if previous == 0 {
                Err("SetThreadExecutionState failed".into())
            } else {
                Ok(Self(PhantomData))
            }
        }

        pub fn check(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: release the request on the same thread that made it.
            unsafe {
                SetThreadExecutionState(CONTINUOUS);
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform {
    use std::process::{Child, Command, Stdio};

    pub struct Guard {
        child: Child,
    }

    impl Guard {
        pub fn acquire() -> Result<Self, String> {
            let mut command = if cfg!(target_os = "macos") {
                let mut cmd = Command::new("/usr/bin/caffeinate");
                cmd.args(["-i", "-w", &std::process::id().to_string()]);
                cmd
            } else {
                let mut cmd = Command::new("/usr/bin/systemd-inhibit");
                cmd.args([
                    "--who=handfree",
                    "--why=Prevent sleep",
                    "--what=sleep",
                    "--mode=block",
                    "/usr/bin/cat",
                ]);
                cmd
            };
            let child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("cannot start sleep inhibitor: {e}"))?;
            Ok(Self { child })
        }

        pub fn check(&mut self) -> Result<(), String> {
            match self.child.try_wait() {
                Ok(Some(status)) => Err(format!("sleep inhibitor exited ({status})")),
                Ok(None) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    pub struct Guard;

    impl Guard {
        pub fn acquire() -> Result<Self, String> {
            Err("sleep inhibition is not supported on this platform".into())
        }

        pub fn check(&mut self) -> Result<(), String> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_home::scratch_home;

    #[test]
    fn modes_persist_and_invalid_input_changes_nothing() {
        let scratch = scratch_home("prevent-sleep");
        let _ = settings::save_setting("mouse", json!(false));
        let mut power = PreventSleep::load();
        assert_eq!(power.mode(), "off");
        assert!(!power.requested(false) && !power.requested(true));
        assert!(power.command("working").is_ok());
        assert!(power.command("invalid").is_err());
        assert_eq!(PreventSleep::load().mode(), "working");
        assert!(!power.requested(false) && power.requested(true));
        assert!(power.command("always").is_ok());
        assert!(power.requested(false) && power.requested(true));
        assert!(power.command("status").unwrap().contains("always"));
        assert!(power.command("off").is_ok());
        assert!(!power.requested(false) && !power.requested(true));
        let saved = settings::read_settings().unwrap();
        assert_eq!(saved.get(KEY).and_then(Value::as_str), Some("off"));
        assert_eq!(saved.get("mouse"), Some(&json!(false)));
        drop(scratch);
    }
}
