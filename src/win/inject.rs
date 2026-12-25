//! 用 SendInput 直接打字，不经过剪贴板。

use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_CAPITAL, VK_CONTROL,
    VK_LWIN, VK_MENU, VK_RWIN,
};

/// 打在 dwExtraInfo 上，让自己的钩子认出自己发的按键。
pub const MAGIC: usize = 0x434C_5643; // "CLVC"

/// 一次 SendInput 发送的 UTF-16 单元数。分批发是为了照顾处理输入较慢的程序。
const BATCH_UNITS: usize = 32;

#[derive(Clone, Copy)]
pub struct Key {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
}

fn input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MAGIC,
            },
        },
    }
}

pub fn capslock_tap() -> [INPUT; 2] {
    [
        input(VK_CAPITAL.0, 0x3A, KEYBD_EVENT_FLAGS(0)),
        input(VK_CAPITAL.0, 0x3A, KEYEVENTF_KEYUP),
    ]
}

/// 被吞掉的按键原样补发（只发按下，松开由物理键盘给出）。
pub fn replay(key: Key) -> INPUT {
    let flags = if key.extended {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    input(key.vk, key.scan, flags)
}

/// 返回是否全部发出。
pub fn send(inputs: &[INPUT]) -> bool {
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    sent as usize == inputs.len()
}

/// 用户还按着 Ctrl/Alt/Win 时打字会触发快捷键，等他松开（最多两秒）。
fn wait_for_modifiers() -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let held = [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
            .into_iter()
            .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0);
        if !held {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        sleep(Duration::from_millis(20));
    }
}

fn flush(batch: &mut Vec<INPUT>) -> bool {
    let ok = send(batch);
    batch.clear();
    ok
}

/// 把文本打到当前焦点处。注意：目标是管理员权限窗口时系统会静默拦截。
pub fn type_text(text: &str) -> bool {
    if !wait_for_modifiers() {
        return false;
    }
    let mut batch = Vec::with_capacity(BATCH_UNITS * 2 + 4);
    let mut units = [0u16; 2];
    // 按字符装批，代理对不会被拆到两批里
    for ch in text.chars().filter(|c| !c.is_control()) {
        for &unit in ch.encode_utf16(&mut units).iter() {
            batch.push(input(0, unit, KEYEVENTF_UNICODE));
            batch.push(input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
        if batch.len() >= BATCH_UNITS * 2 {
            if !flush(&mut batch) {
                return false;
            }
            sleep(Duration::from_millis(2));
        }
    }
    batch.is_empty() || flush(&mut batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetWindowTextW,
        PeekMessageW, SetForegroundWindow, TranslateMessage, MSG, PM_REMOVE, WINDOW_EX_STYLE,
        WINDOW_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    fn pump() {
        let mut msg = MSG::default();
        for _ in 0..50 {
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            sleep(Duration::from_millis(10));
        }
    }

    /// 真的往一个输入框里打字。需要桌面会话，设 CAPSLOCKVOICE_GUI_TEST=1 时运行。
    #[test]
    fn types_into_a_real_edit_control() {
        if std::env::var_os("CAPSLOCKVOICE_GUI_TEST").is_none() {
            return;
        }
        // 多行输入框
        let style = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_VISIBLE.0 | 0x4);
        let edit = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                &HSTRING::new(),
                style,
                0,
                0,
                600,
                200,
                None,
                None,
                None,
                None,
            )
        }
        .expect("创建输入框");
        unsafe {
            let _ = SetForegroundWindow(edit);
            let _ = SetFocus(Some(edit));
        }
        pump();
        if unsafe { GetForegroundWindow() } != edit {
            println!("inject: 拿不到前台焦点，跳过");
        } else {
            // 超过一个批次，并包含代理对和控制字符
            let text = "帮我把 review 意见整理一下，今天 3 点前发出。😀".repeat(5);
            assert!(type_text(&format!("{text}\n\t")));
            pump();
            let mut buf = [0u16; 1024];
            let n = unsafe { GetWindowTextW(edit, &mut buf) } as usize;
            assert_eq!(String::from_utf16_lossy(&buf[..n]), text);
            println!("inject: 中文、英文、emoji 共 {n} 个 UTF-16 单元逐字一致");
        }
        unsafe {
            let _ = DestroyWindow(edit);
        }
    }
}
