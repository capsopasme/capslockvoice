//! 低级键盘钩子线程。回调里只做状态切换和非阻塞的投递。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use capslockvoice::asr::MAX_RECORD_SECS;
use capslockvoice::gesture::{self, Action, Event, Gesture, Outcome};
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
use super::focus;
use super::inject::{self, Key};
use super::ui::Ui;

/// 按住超过这么久算长按。短于它就是普通的大小写切换。
const HOLD_MS: u32 = 300;
/// 按住期间多久复核一次“还看不看得到键盘”。松开后这个定时器就关掉。
const WATCH_MS: u32 = 200;

/// 置位后钩子放行一切按键。用于弹出致命错误框的时候。
static DISABLED: AtomicBool = AtomicBool::new(false);

pub fn disable() {
    DISABLED.store(true, Ordering::Relaxed);
}

/// 会话锁定/休眠：松开事件可能收不到了
pub const WM_HOOK_RESET: u32 = WM_APP + 100;
/// 解锁/唤醒：重新挂钩子，系统可能已经把它摘掉了
pub const WM_HOOK_REINSTALL: u32 = WM_APP + 101;

struct State {
    gesture: Gesture,
    audio: Sender<Cmd>,
    ui: Ui,
    timer: usize,
    watch: usize,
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
            watch: 0,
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
                let (timer, watch) =
                    STATE.with(|s| s.borrow().as_ref().map_or((0, 0), |s| (s.timer, s.watch)));
                let id = msg.wParam.0;
                if id != 0 && (id == timer || id == watch) {
                    // 按住期间切到了管理员窗口或安全桌面，松开事件收不到了：放弃这次录音
                    if focus::keyboard_hidden() {
                        handle(Event::Reset, None);
                    } else if id == timer {
                        handle(Event::Timer, None);
                    }
                }
            }
            WM_HOOK_RESET => {
                handle(Event::Reset, None);
            }
            WM_HOOK_REINSTALL => {
                handle(Event::Reset, None);
                // 先装新的再卸旧的：万一装不上，旧钩子还在。
                // 这里不能弹窗，弹窗的模态循环会丢掉发给本线程的消息
                if let Some(new) = install() {
                    unsafe {
                        let _ = UnhookWindowsHookEx(hook);
                    }
                    hook = new;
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
        let holding = matches!(
            state.gesture.state(),
            gesture::State::Pending | gesture::State::Recording | gesture::State::Consumed
        );
        if !holding {
            disarm(&mut state.watch);
        } else if state.watch == 0 {
            arm(&mut state.watch, WATCH_MS);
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
    if code == HC_ACTION as i32 && !DISABLED.load(Ordering::Relaxed) {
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

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Receiver;
    use std::thread::sleep;
    use std::time::Duration;

    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    };

    use super::*;

    /// 模拟一次物理按键（不带 MAGIC，钩子当作用户按的）。
    fn press(ms: u64) {
        let input = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CAPITAL,
                    wScan: 0x3A,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let send = |i: INPUT| unsafe { SendInput(&[i], size_of::<INPUT>() as i32) };
        send(input(KEYBD_EVENT_FLAGS(0)));
        sleep(Duration::from_millis(ms));
        send(input(KEYEVENTF_KEYUP));
        sleep(Duration::from_millis(300));
    }

    fn drain(rx: &Receiver<Cmd>) -> String {
        rx.try_iter()
            .map(|c| match c {
                Cmd::Start => 'S',
                Cmd::Finish => 'F',
                Cmd::Cancel => 'C',
            })
            .collect()
    }

    /// 真的装钩子、真的按键。正常桌面上的长按必须以“上屏”结束：
    /// 复核定时器一旦误判，长按就全部失效。
    #[test]
    fn real_hook_commits_a_hold_and_drops_a_tap() {
        if std::env::var_os("CAPSLOCKVOICE_GUI_TEST").is_none() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let hook = start(tx, Ui::dummy()).expect("装钩子");
        for round in ["首次", "重装钩子后"] {
            press(1200);
            assert_eq!(drain(&rx), "SF", "{round}长按");
            press(60);
            assert_eq!(drain(&rx), "SC", "{round}短按");
            press(60); // 把大小写状态切回去
            assert_eq!(drain(&rx), "SC", "{round}短按");
            unsafe {
                let _ = PostThreadMessageW(hook.thread_id, WM_HOOK_REINSTALL, WPARAM(0), LPARAM(0));
            }
            sleep(Duration::from_millis(300));
        }
        hook.stop();
        println!("hook: 长按上屏、短按丢弃，重装钩子前后一致");
    }
}
