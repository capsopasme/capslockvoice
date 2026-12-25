//! 判断键盘钩子现在还看不看得到按键。
//!
//! 有两种情况钩子收不到按键：前台是权限比我们高的窗口（UIPI），或输入桌面切到了
//! 安全桌面（UAC、Ctrl+Alt+Del）。按住 CapsLock 期间发生这种事，松开事件就丢了。
//!
//! 不能用 `GetAsyncKeyState(VK_CAPITAL)` 查键是否还按着：钩子吞掉的按键不会进入
//! 系统的按键状态，正按着它也返回“没按”（见下面的测试）。

use std::sync::OnceLock;

use windows::core::w;
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HWND, LPARAM, WPARAM};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, PostMessageW, RegisterWindowMessageW,
};

pub fn keyboard_hidden() -> bool {
    on_secure_desktop() || outranks_us(unsafe { GetForegroundWindow() })
}

fn on_secure_desktop() -> bool {
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(desktop) => {
            let _ = unsafe { CloseDesktop(desktop) };
            false
        }
        Err(_) => true,
    }
}

/// UIPI 不让低权限进程给高权限窗口发消息，键盘钩子受的是同一种隔离。
/// 发一个对方不认识、会直接忽略的消息，看是否被拒绝。
fn outranks_us(hwnd: HWND) -> bool {
    static PROBE: OnceLock<u32> = OnceLock::new();
    let probe = *PROBE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("CapsLockVoice.Probe")) });
    if hwnd.is_invalid() {
        return false;
    }
    unsafe { PostMessageW(Some(hwnd), probe, WPARAM(0), LPARAM(0)) }
        .is_err_and(|e| e.code() == ERROR_ACCESS_DENIED.to_hresult())
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread::{self, sleep};
    use std::time::Duration;

    use windows::core::HSTRING;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_KEYUP, VK_CAPITAL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DestroyWindow, GetMessageW, PeekMessageW,
        PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG,
        PM_NOREMOVE, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_QUIT,
    };

    use super::*;

    const MARK: usize = 0x7E57;
    static SWALLOW: AtomicBool = AtomicBool::new(true);

    unsafe extern "system" fn test_hook(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        if code >= 0 && SWALLOW.load(Ordering::SeqCst) {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if info.dwExtraInfo == MARK {
                return windows::Win32::Foundation::LRESULT(1);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn capslock(flags: KEYBD_EVENT_FLAGS) {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CAPITAL,
                    wScan: 0x3A,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: MARK,
                },
            },
        };
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
        sleep(Duration::from_millis(100));
    }

    fn capslock_is_down() -> bool {
        (unsafe { GetAsyncKeyState(i32::from(VK_CAPITAL.0)) }) < 0
    }

    fn gui_tests() -> bool {
        std::env::var_os("CAPSLOCKVOICE_GUI_TEST").is_some()
    }

    #[test]
    fn swallowed_key_never_shows_as_pressed() {
        if !gui_tests() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let hook = thread::spawn(move || unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(test_hook), None, 0).expect("装钩子");
            tx.send(GetCurrentThreadId()).unwrap();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
            let _ = UnhookWindowsHookEx(hook);
        });
        let thread_id = rx.recv().unwrap();

        SWALLOW.store(true, Ordering::SeqCst);
        capslock(KEYBD_EVENT_FLAGS(0));
        let swallowed = capslock_is_down();
        capslock(KEYEVENTF_KEYUP);

        // 对照组：放行时系统能看到它按下了，说明上面的读数是有意义的
        SWALLOW.store(false, Ordering::SeqCst);
        capslock(KEYBD_EVENT_FLAGS(0));
        let passed = capslock_is_down();
        capslock(KEYEVENTF_KEYUP);
        // 把大小写状态切回去
        capslock(KEYBD_EVENT_FLAGS(0));
        capslock(KEYEVENTF_KEYUP);

        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        hook.join().unwrap();
        println!("keystate: 吞掉的键读数={swallowed}，放行的键读数={passed}");
        assert!(passed, "对照组读不到按键状态");
        assert!(!swallowed, "吞掉的键也进了系统按键状态");
    }

    #[test]
    fn probe_is_refused_by_a_higher_integrity_window() {
        const CHILD: &str = "CAPSLOCKVOICE_PROBE_HWND";
        // 子进程分支：以低完整性级别运行，用退出码带回结果
        if let Ok(h) = std::env::var(CHILD) {
            let hwnd = HWND(h.parse::<isize>().unwrap() as *mut _);
            std::process::exit(if outranks_us(hwnd) { 42 } else { 43 });
        }
        if !gui_tests() {
            return;
        }
        assert!(!on_secure_desktop(), "普通桌面被当成了安全桌面");
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                &HSTRING::new(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }
        .expect("创建窗口");
        assert!(!outranks_us(window), "同级窗口不应被拒绝");

        let dir = std::env::temp_dir().join(format!("clv-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let probe = dir.join("probe.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &probe).unwrap();
        let labelled = Command::new("icacls")
            .arg(&probe)
            .args(["/setintegritylevel", "low"])
            .status()
            .unwrap();
        assert!(labelled.success(), "icacls 失败");
        let status = Command::new(&probe)
            .args([
                "probe_is_refused_by_a_higher_integrity_window",
                "--nocapture",
            ])
            .env(CHILD, (window.0 as isize).to_string())
            .status()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        unsafe {
            let _ = DestroyWindow(window);
        }
        assert_eq!(status.code(), Some(42), "低权限进程没有识别出高权限窗口");
        println!("uipi: 低权限进程能识别出高权限窗口");
    }
}
