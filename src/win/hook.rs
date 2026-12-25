//! 低级键盘钩子线程。回调里只做状态切换和非阻塞的投递。

use std::cell::RefCell;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use capslockvoice::asr::MAX_RECORD_SECS;
use capslockvoice::gesture::{Action, Event, Gesture, Outcome};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_CAPITAL, VK_CONTROL, VK_LWIN, VK_MENU, VK_PACKET, VK_RWIN,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KillTimer, PeekMessageW, PostThreadMessageW, SetTimer,
    SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG,
    PM_NOREMOVE, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_TIMER,
};

use super::audio::Cmd;
use super::inject::{self, Key};
use super::ui::Ui;

/// 按住超过这么久算长按。短于它就是普通的大小写切换。
const HOLD_MS: u32 = 300;

/// 会话锁定/休眠：松开事件可能收不到了
pub const WM_HOOK_RESET: u32 = WM_APP + 100;
/// 解锁/唤醒：重新挂钩子，系统可能已经把它摘掉了
pub const WM_HOOK_REINSTALL: u32 = WM_APP + 101;

struct State {
    gesture: Gesture,
    audio: Sender<Cmd>,
    ui: Ui,
    timer: usize,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub struct Hook {
    pub thread_id: u32,
    join: JoinHandle<()>,
}

impl Hook {
    pub fn stop(self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = self.join.join();
    }
}

pub fn start(audio: Sender<Cmd>, ui: Ui) -> Option<Hook> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let join = thread::spawn(move || run(audio, ui, ready_tx));
    let thread_id = ready_rx.recv().ok()??;
    Some(Hook { thread_id, join })
}

fn install() -> Option<HHOOK> {
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), Some(module.into()), 0).ok()
    }
}

fn run(audio: Sender<Cmd>, ui: Ui, ready: Sender<Option<u32>>) {
    let mut msg = MSG::default();
    unsafe {
        // 机器忙的时候也要及时响应按键
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        // 先建好消息队列，之后别的线程才能投递进来
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            gesture: Gesture::new(),
            audio,
            ui,
            timer: 0,
        });
    });
    let Some(mut hook) = install() else {
        let _ = ready.send(None);
        STATE.with(|s| s.borrow_mut().take());
        return;
    };
    let _ = ready.send(Some(unsafe { GetCurrentThreadId() }));

    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        match msg.message {
            // KillTimer 不会撤回已经入队的 WM_TIMER，所以要核对编号
            WM_TIMER => {
                let current = STATE.with(|s| s.borrow().as_ref().map_or(0, |s| s.timer));
                if current != 0 && msg.wParam.0 == current {
                    handle(Event::Timer, None);
                }
            }
            WM_HOOK_RESET => {
                handle(Event::Reset, None);
            }
            WM_HOOK_REINSTALL => {
                handle(Event::Reset, None);
                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                }
                match install() {
                    Some(new) => hook = new,
                    None => super::error_box("键盘钩子重新安装失败，请重启本程序"),
                }
            }
            _ => {}
        }
    }

    handle(Event::Reset, None);
    unsafe {
        let _ = UnhookWindowsHookEx(hook);
    }
    // 丢掉 Sender，让录音线程退出
    STATE.with(|s| s.borrow_mut().take());
}

/// 推进状态机并执行动作。返回是否吞掉当前按键。
fn handle(event: Event, key: Option<Key>) -> bool {
    let (swallow, keys) = STATE.with(|cell| {
        // 回调理论上不会重入；万一重入，放行按键，不能 panic
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return (false, Vec::new());
        };
        let Some(state) = guard.as_mut() else {
            return (false, Vec::new());
        };
        let Outcome { swallow, actions } = state.gesture.on(event);
        let mut keys = Vec::new();
        for action in actions {
            match action {
                Action::StartCapture => {
                    let _ = state.audio.send(Cmd::Start);
                }
                Action::FinishCapture => {
                    let _ = state.audio.send(Cmd::Finish);
                    state.ui.recording(false);
                }
                Action::CancelCapture => {
                    let _ = state.audio.send(Cmd::Cancel);
                    state.ui.recording(false);
                }
                Action::ArmHoldTimer => arm(&mut state.timer, HOLD_MS),
                Action::ArmMaxTimer => arm(&mut state.timer, MAX_RECORD_SECS as u32 * 1000),
                Action::DisarmTimer => disarm(&mut state.timer),
                Action::ShowRecording => state.ui.recording(true),
                Action::ToggleCapsLock => keys.extend(inject::capslock_tap()),
                Action::ReplayKey => keys.extend(key.map(inject::replay)),
            }
        }
        (swallow, keys)
    });
    // 释放借用之后再发送：SendInput 会让钩子看到这些按键
    if !keys.is_empty() {
        inject::send(&keys);
    }
    swallow
}

fn arm(timer: &mut usize, ms: u32) {
    disarm(timer);
    *timer = unsafe { SetTimer(None, 0, ms, None) };
}

fn disarm(timer: &mut usize) {
    if *timer != 0 {
        unsafe {
            let _ = KillTimer(None, *timer);
        }
        *timer = 0;
    }
}

fn modifier_down() -> bool {
    let down = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0;
    [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(down)
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: code == HC_ACTION 时 lparam 指向系统提供的 KBDLLHOOKSTRUCT
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // 自己发出去的按键（补发的 CapsLock、上屏的文字）一律放行
        if info.dwExtraInfo != inject::MAGIC {
            let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let up = matches!(wparam.0 as u32, WM_KEYUP | WM_SYSKEYUP);
            let vk = info.vkCode as u16;
            let event = if vk == VK_CAPITAL.0 {
                if down {
                    Some(Event::CapsDown {
                        modified: modifier_down(),
                    })
                } else if up {
                    Some(Event::CapsUp)
                } else {
                    None
                }
            } else if down && vk != VK_PACKET.0 {
                Some(Event::OtherKeyDown)
            } else {
                None
            };
            if let Some(event) = event {
                let key = Key {
                    vk,
                    scan: info.scanCode as u16,
                    extended: info.flags.0 & LLKHF_EXTENDED.0 != 0,
                };
                if handle(event, Some(key)) {
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
