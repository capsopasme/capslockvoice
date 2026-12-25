//! 托盘图标（灰：加载中，蓝：就绪，红：录音，黄：识别中）和右键“退出”。
//! 同时接收锁屏、休眠通知并转给钩子线程。

use std::cell::Cell;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    RegisterSuspendResumeNotification, UnregisterSuspendResumeNotification, HPOWERNOTIFY,
};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, DEVICE_NOTIFY_WINDOW_HANDLE,
    HICON, ICONINFO, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, SM_CXSMICON,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_NULL, WM_POWERBROADCAST, WM_RBUTTONUP,
    WM_WTSSESSION_CHANGE, WNDCLASSW, WS_OVERLAPPED,
};

use super::hook::{WM_HOOK_REINSTALL, WM_HOOK_RESET};
use super::APP_NAME;

const WM_TRAY: u32 = WM_APP + 1;
const WM_STATE: u32 = WM_APP + 2;
const WM_NOTICE: u32 = WM_APP + 3;

const STATE_READY: usize = 0;
const STATE_RECORDING_ON: usize = 1;
const STATE_RECORDING_OFF: usize = 2;
const STATE_BUSY_ON: usize = 3;
const STATE_BUSY_OFF: usize = 4;

const TRAY_ID: u32 = 1;
const MENU_QUIT: usize = 1;

const PBT_APMSUSPEND: usize = 0x4;
const PBT_APMRESUMEAUTOMATIC: usize = 0x12;
const WTS_CONSOLE_CONNECT: usize = 0x1;
const WTS_REMOTE_CONNECT: usize = 0x3;
const WTS_SESSION_LOCK: usize = 0x7;
const WTS_SESSION_UNLOCK: usize = 0x8;

#[derive(Clone, Copy)]
pub enum Notice {
    MicFailed = 1,
    MicSilent = 2,
    InjectFailed = 3,
}

/// 供其他线程使用的句柄，只做 PostMessage，永不阻塞。
#[derive(Clone, Copy)]
pub struct Ui(isize);

impl Ui {
    fn post(self, msg: u32, wparam: usize, lparam: isize) {
        unsafe {
            let hwnd = HWND(self.0 as *mut _);
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(lparam));
        }
    }

    pub fn ready(self) {
        self.post(WM_STATE, STATE_READY, 0);
    }

    pub fn recording(self, on: bool) {
        let s = if on {
            STATE_RECORDING_ON
        } else {
            STATE_RECORDING_OFF
        };
        self.post(WM_STATE, s, 0);
    }

    pub fn busy(self, on: bool) {
        let s = if on { STATE_BUSY_ON } else { STATE_BUSY_OFF };
        self.post(WM_STATE, s, 0);
    }

    pub fn notice(self, notice: Notice, code: i32) {
        self.post(WM_NOTICE, notice as usize, code as isize);
    }

    pub fn quit(self) {
        self.post(WM_CLOSE, 0, 0);
    }

    /// 测试用：没有窗口，发出的消息无人处理。
    #[cfg(test)]
    pub fn dummy() -> Self {
        Self(0)
    }
}

// 只在 UI 线程访问。全用 Cell：菜单和 Shell_NotifyIcon 会让窗口过程重入。
thread_local! {
    static HWND_MAIN: Cell<isize> = const { Cell::new(0) };
    static HOOK_THREAD: Cell<u32> = const { Cell::new(0) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static READY: Cell<bool> = const { Cell::new(false) };
    static RECORDING: Cell<bool> = const { Cell::new(false) };
    static BUSY: Cell<u32> = const { Cell::new(0) };
    static ICONS: Cell<[isize; 4]> = const { Cell::new([0; 4]) };
    static POWER_NOTIFY: Cell<Option<HPOWERNOTIFY>> = const { Cell::new(None) };
}

pub fn create() -> Option<Ui> {
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class_name: PCWSTR = w!("CapsLockVoiceWindow");
        let class = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return None;
        }
        // 普通的隐藏顶层窗口。不能用 message-only 窗口：它收不到广播消息
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            &HSTRING::from(APP_NAME),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()?;
        HWND_MAIN.set(hwnd.0 as isize);

        ICONS.set(
            [
                (0x90, 0x90, 0x90),
                (0x25, 0x7C, 0xF0),
                (0xE5, 0x39, 0x35),
                (0xF5, 0xA6, 0x23),
            ]
            .map(|rgb| make_icon(rgb).map_or(0, |i| i.0 as isize)),
        );

        // 资源管理器重启后图标会消失，需要重新添加
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        // 以管理员身份运行时，UIPI 会拦掉资源管理器（普通权限）发来的消息
        for msg in [TASKBAR_CREATED.get(), WM_TRAY] {
            let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None);
        }
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        // 新式待机（S0）的机器要显式注册才能收到休眠/唤醒通知
        POWER_NOTIFY.set(
            RegisterSuspendResumeNotification(HANDLE(hwnd.0), DEVICE_NOTIFY_WINDOW_HANDLE).ok(),
        );
        notify(NIM_ADD, None);
        Some(Ui(hwnd.0 as isize))
    }
}

pub fn message_loop(hook_thread: u32) {
    HOOK_THREAD.set(hook_thread);
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            DispatchMessageW(&msg);
        }
    }
}

fn copy_wide(dst: &mut [u16], text: &str) {
    let mut n = 0;
    for (slot, unit) in dst.iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
        n += 1;
    }
    let end = n.min(dst.len() - 1);
    dst[end] = 0;
}

fn icon_data() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(HWND_MAIN.get() as *mut _),
        uID: TRAY_ID,
        ..Default::default()
    }
}

/// 按当前状态添加/更新托盘图标；`balloon` 非空时同时弹出提示。
fn notify(action: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE, balloon: Option<&str>) {
    let (index, tip) = if RECORDING.get() {
        (2, "正在录音，松开 CapsLock 上屏")
    } else if !READY.get() {
        (0, "正在加载模型…")
    } else if BUSY.get() > 0 {
        (3, "识别中…")
    } else {
        (1, "长按 CapsLock 说话")
    };
    let mut data = icon_data();
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = HICON(ICONS.get()[index] as *mut _);
    copy_wide(&mut data.szTip, &format!("{APP_NAME}：{tip}"));
    if let Some(text) = balloon {
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_WARNING;
        copy_wide(&mut data.szInfoTitle, APP_NAME);
        copy_wide(&mut data.szInfo, text);
    }
    unsafe {
        if !Shell_NotifyIconW(action, &data).as_bool() && action == NIM_MODIFY {
            // 开机时资源管理器还没就绪的话，当初可能没添加成功
            let _ = Shell_NotifyIconW(NIM_ADD, &data);
        }
    }
}

pub fn remove_icon() {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data());
    }
}

/// 现画一个带麦克风图形的圆形图标，省掉资源文件。
fn make_icon((r, g, b): (u8, u8, u8)) -> Option<HICON> {
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON).max(16);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(color.into());
            return None;
        }
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (size * size) as usize);
        for (i, px) in pixels.iter_mut().enumerate() {
            let x = ((i as i32 % size) as f32 + 0.5) / size as f32 - 0.5;
            let y = ((i as i32 / size) as f32 + 0.5) / size as f32 - 0.5;
            // 有向距离转覆盖率，当抗锯齿用
            let cover = |d: f32| (0.5 - d * size as f32).clamp(0.0, 1.0);
            let segment = |x0: f32, y0: f32, y1: f32| (x - x0).hypot(y - y.clamp(y0, y1));
            let disc = cover(x.hypot(y) - 0.49);
            let head = cover(segment(0.0, -0.19, 0.02) - 0.12);
            let stem = cover(segment(0.0, 0.20, 0.30) - 0.045);
            let base = cover((y - 0.30).hypot(x - x.clamp(-0.13, 0.13)) - 0.045);
            let white = head.max(stem).max(base);
            // 预乘 alpha 的 BGRA
            let mix = |c: u8| ((f32::from(c) * (1.0 - white) + 255.0 * white) * disc) as u32;
            *px = ((disc * 255.0) as u32) << 24 | mix(r) << 16 | mix(g) << 8 | mix(b);
        }
        // 透明度由颜色位图的 alpha 决定，掩码全零即可（不传数据的话内容是未定义的）
        let zeros = vec![0u8; ((size as usize).div_ceil(16) * 2) * size as usize];
        let mask = CreateBitmap(size, size, 1, 1, Some(zeros.as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        });
        let _ = DeleteObject(mask.into());
        let _ = DeleteObject(color.into());
        icon.ok()
    }
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let title = HSTRING::from(format!("{APP_NAME} {}", env!("CARGO_PKG_VERSION")));
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &title);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("退出"));
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // 不先置前，点别处菜单不会消失
        let _ = SetForegroundWindow(hwnd);
        let choice = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            at.x,
            at.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if choice.0 as usize == MENU_QUIT {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn tell_hook(msg: u32) {
    let thread = HOOK_THREAD.get();
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, msg, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY => {
            if matches!(lparam.0 as u32, WM_RBUTTONUP | WM_CONTEXTMENU) {
                show_menu(hwnd);
            }
        }
        WM_STATE => {
            match wparam.0 {
                STATE_READY => READY.set(true),
                STATE_RECORDING_ON => RECORDING.set(true),
                STATE_RECORDING_OFF => {
                    // 短按每次都会走到这里，状态没变就不去打扰资源管理器
                    if !RECORDING.replace(false) {
                        return LRESULT(0);
                    }
                }
                STATE_BUSY_ON => BUSY.set(BUSY.get() + 1),
                STATE_BUSY_OFF => BUSY.set(BUSY.get().saturating_sub(1)),
                _ => {}
            }
            notify(NIM_MODIFY, None);
        }
        WM_NOTICE => {
            let text = match wparam.0 {
                x if x == Notice::MicFailed as usize => format!(
                    "打不开麦克风（错误 0x{:08X}）。请检查设备，以及“设置 → 隐私和安全性 → 麦克风”里是否允许桌面应用访问。",
                    lparam.0 as u32
                ),
                x if x == Notice::MicSilent as usize => {
                    "麦克风没有任何声音：可能被静音，或隐私设置不允许桌面应用访问。".to_string()
                }
                _ => "文字没能打出去（按键被拦截，或 Ctrl/Alt/Win 一直按着）。".to_string(),
            };
            notify(NIM_MODIFY, Some(&text));
        }
        WM_WTSSESSION_CHANGE => match wparam.0 {
            WTS_SESSION_LOCK => tell_hook(WM_HOOK_RESET),
            WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                tell_hook(WM_HOOK_REINSTALL)
            }
            _ => {}
        },
        WM_POWERBROADCAST => {
            match wparam.0 {
                PBT_APMSUSPEND => tell_hook(WM_HOOK_RESET),
                PBT_APMRESUMEAUTOMATIC => tell_hook(WM_HOOK_REINSTALL),
                _ => {}
            }
            return LRESULT(1);
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                remove_icon();
            }
        }
        WM_DESTROY => unsafe {
            super::begin_quit();
            remove_icon();
            if let Some(handle) = POWER_NOTIFY.take() {
                let _ = UnregisterSuspendResumeNotification(handle);
            }
            let _ = WTSUnRegisterSessionNotification(hwnd);
            PostQuitMessage(0);
        },
        m if m == TASKBAR_CREATED.get() && m != 0 => notify(NIM_ADD, None),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}
