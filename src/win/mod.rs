//! 进程装配。四个线程，空闲时全部阻塞在系统调用上，不轮询、不设周期定时器：
//!
//! - UI（主线程）：托盘图标、锁屏/休眠通知
//! - hook：低级键盘钩子。单独一个线程，保证它永远不会被别的事情卡住
//!   （钩子超时会被 Windows 悄悄摘掉）
//! - audio：只在按住 CapsLock 时打开麦克风
//! - asr：识别并上屏
//!
//! 整个程序不写任何文件。

mod audio;
mod focus;
mod hook;
mod inject;
mod ui;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use capslockvoice::asr::Asr;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND};

pub const APP_NAME: &str = "CapsLockVoice";
/// 模型目录，相对 exe 所在目录（启动时会切过去，避免中文路径问题）。
const MODEL_DIR: &str = "models";

/// 点了“退出”之后不再识别、不再打字。
static QUITTING: AtomicBool = AtomicBool::new(false);

pub fn begin_quit() {
    QUITTING.store(true, Ordering::Relaxed);
}

fn quitting() -> bool {
    QUITTING.load(Ordering::Relaxed)
}

pub fn error_box(text: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(APP_NAME),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// 两个实例会把每句话打两遍。
fn already_running() -> bool {
    const NAME: PCWSTR = w!("Local\\capslockvoice-single-instance");
    unsafe {
        // 句柄故意不关：活到进程结束
        let created = CreateMutexW(None, false, NAME);
        created.is_err() || GetLastError() == ERROR_ALREADY_EXISTS
    }
}

/// Windows 11 会把没有可见窗口的进程划进“效率模式”降频运行，识别会明显变慢。
/// 本程序平时完全不占 CPU，工作时应当全速跑完尽快休眠。
fn opt_out_of_throttling() {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    unsafe {
        // 老系统不支持就算了
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        );
    }
}

fn recognizer_threads() -> i32 {
    let logical = thread::available_parallelism().map_or(2, |n| n.get());
    (logical / 2).clamp(1, 4) as i32
}

pub fn run() {
    if already_running() {
        return;
    }
    std::panic::set_hook(Box::new(|info| {
        // 弹窗会一直挡到用户点掉为止，先让钩子放行所有按键
        hook::disable();
        error_box(&format!("程序异常，即将退出：\n{info}"))
    }));
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    opt_out_of_throttling();

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    if let Some(dir) = exe_dir {
        if std::env::set_current_dir(&dir).is_err() {
            error_box("无法进入程序所在目录");
            return;
        }
    }

    let Some(ui) = ui::create() else {
        error_box("无法创建托盘窗口");
        return;
    };

    let (audio_tx, audio_rx) = mpsc::channel::<audio::Cmd>();
    let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<f32>>();

    // 模型加载要一两秒，放在识别线程里；这期间录的音会排队，不会丢
    let asr = thread::spawn(move || recognize(pcm_rx, ui));
    let audio = thread::spawn(move || audio::run(audio_rx, pcm_tx, ui));
    let Some(hook) = hook::start(audio_tx, ui) else {
        error_box("无法安装键盘钩子");
        ui::remove_icon();
        return;
    };

    ui::message_loop(hook.thread_id);

    // 依次收尾：钩子线程退出 → 命令通道断开 → 录音线程退出 → 音频通道断开 → 识别线程退出
    hook.stop();
    let _ = audio.join();
    let _ = asr.join();
}

fn recognize(rx: mpsc::Receiver<Vec<f32>>, ui: ui::Ui) {
    let mut asr = match Asr::load(MODEL_DIR, recognizer_threads()) {
        Ok(asr) => asr,
        Err(e) => {
            // 先退出（摘掉键盘钩子）再弹窗
            ui.quit();
            error_box(&format!(
                "{e}\n\n请确认 models 文件夹和 capslockvoice.exe 放在一起。"
            ));
            return;
        }
    };
    ui.ready();
    for samples in rx {
        if quitting() {
            break;
        }
        let text = asr.transcribe(samples);
        if !quitting() && !text.is_empty() && !inject::type_text(&text) {
            ui.notice(ui::Notice::InjectFailed, 0);
        }
        ui.busy(false);
    }
}
