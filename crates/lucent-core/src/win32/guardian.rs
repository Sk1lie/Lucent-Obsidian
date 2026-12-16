//! Out-of-process taskbar guardian.
//!
//! In-process hooks cannot run when lucent is hard-killed (Task Manager "End task",
//! `taskkill /F`, a debugger stop, a fatal fault). The guardian is a second, windowless copy of the
//! same executable that waits on lucent's process handle; the moment lucent exits, it repairs
//! the taskbar from the persisted original state if lucent did not already restore it.

use std::os::windows::process::CommandExt;
use std::process::Command;

use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, DETACHED_PROCESS, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use super::taskbar;

pub const GUARDIAN_FLAG: &str = "--lucent-guardian";

/// Launch the guardian for the current process. Failure is logged, never fatal.
pub fn spawn() {
    let Ok(exe) = std::env::current_exe() else { return };
    let result = Command::new(exe)
        .arg(GUARDIAN_FLAG)
        .arg(std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW.0 | DETACHED_PROCESS.0)
        .spawn();
    if let Err(err) = result {
        eprintln!("[lucent] could not start taskbar guardian: {err}");
    }
}

/// Guardian entry point: block until `pid` exits, then repair if needed.
pub fn run(pid: u32) {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            // The watched process is already gone.
            taskbar::repair_from_persisted();
            super::appbar::repair_from_persisted();
            return;
        };
        // Release startup pages before blocking indefinitely on Lucent's handle.
        super::working_set::trim_own_working_set();
        let waited = WaitForSingleObject(handle, INFINITE);
        let mut code = 0u32;
        let _ = windows::Win32::System::Threading::GetExitCodeProcess(handle, &mut code);
        let _ = CloseHandle(handle);
        if waited == WAIT_OBJECT_0 {
            // Exit code 0 after a logged quit is normal; anything else is a crash or a hard kill.
            super::exit_log(&format!("guardian: lucent pid {pid} ended with exit code {code:#x}"));
            taskbar::repair_from_persisted();
            // A killed Lucent never removed its appbars: Explorer would keep their bands off the work area.
            super::appbar::repair_from_persisted();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Single instance, crash-path restore hooks and the exit watchdog (moved from src-tauri's win32/mod.rs)
// ---------------------------------------------------------------------------------------------

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::{BOOL, HSTRING};

use super::exit_log;

/// The Tauri app's mutex. Its name predates both renames: WinGlass, WinGloss and Lucent never run side by side.
pub const TAURI_MUTEX: &str = r"Global\WinGlassSingleInstanceMutex";
/// lucent-obsidian's own mutex: one native dock per session. Former name kept, so it never runs beside an old copy.
pub const OPTIMIZED_MUTEX: &str = r"Local\LucentOptimizedSingleInstance";

/// Keeps the named mutex handle alive for the lifetime of the process.
pub struct SingleInstanceGuard(#[allow(dead_code)] HANDLE);

// The handle is only held, never used across threads.
unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

/// Acquire the named mutex `name`. Returns `None` when another process owns it.
pub fn acquire_single_instance(name: &str) -> Option<SingleInstanceGuard> {
    unsafe {
        let handle = CreateMutexW(None, true, &HSTRING::from(name)).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(SingleInstanceGuard(handle))
    }
}

/// Does some process hold the named mutex `name` (checked without taking it)?
pub fn instance_running(name: &str) -> bool {
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) } {
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            true
        }
        Err(_) => false,
    }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    exit_log(&format!("console control event {ctrl_type}"));
    taskbar::restore();
    // FALSE: let the default handler terminate the process after we restored.
    BOOL(0)
}

/// Install every crash-path restore hook that does not depend on a UI toolkit (panic hook, console Ctrl+C / close).
pub fn install_crash_guards() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        exit_log(&format!("panic on thread {}: {info}", thread.name().unwrap_or("?")));
        taskbar::restore();
        previous(info);
    }));
    unsafe {
        if let Err(err) = SetConsoleCtrlHandler(Some(console_ctrl_handler), true) {
            eprintln!("[lucent] SetConsoleCtrlHandler failed: {err}");
        }
    }
}

static EXIT_WATCHDOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Called once the taskbar has been restored for exit: if WebView2 / COM / GPU teardown stalls, end the
/// process after `EXIT_GRACE` instead of lingering (a lingering lucent holds the single-instance
/// mutex and blocks the next launch). Safe because restoration already happened.
pub fn arm_exit_watchdog() {
    use std::sync::atomic::Ordering;
    if EXIT_WATCHDOG.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("lucent-exit-watchdog".into()).spawn(|| {
        std::thread::sleep(EXIT_GRACE);
        taskbar::restore();
        unsafe {
            let _ = windows::Win32::System::Threading::TerminateProcess(windows::Win32::System::Threading::GetCurrentProcess(), 0);
        }
    });
}
