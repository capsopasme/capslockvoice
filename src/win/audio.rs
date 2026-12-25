//! WASAPI 录音。麦克风只在按住 CapsLock 期间打开：空闲时没有音频流，
//! 不耗电、不阻止系统睡眠、托盘上也不会常亮麦克风图标。
//! 每次录音重新取默认设备，所以插拔耳机、切换默认麦克风都不用处理。

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use capslockvoice::asr::{MAX_RECORD_SECS, SAMPLE_RATE};
use windows::core::Result;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use super::ui::{Notice, Ui};

pub enum Cmd {
    Start,
    /// 松开按键：收尾并送去识别
    Finish,
    /// 短按：丢弃
    Cancel,
}

/// 松开之后再录一小段，人往往在最后一个字没说完时就松手。
const TAIL: Duration = Duration::from_millis(150);
/// 只在录音期间醒来取数据。缓冲区远大于这个间隔，不会丢样本。
const POLL: Duration = Duration::from_millis(40);
/// 缓冲区时长，单位 100ns
const BUFFER_DURATION: i64 = 10_000_000;
const MAX_SAMPLES: usize = MAX_RECORD_SECS * SAMPLE_RATE;

struct Stream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

impl Stream {
    fn open(devices: &IMMDeviceEnumerator) -> Result<Self> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: SAMPLE_RATE as u32,
            nAvgBytesPerSec: SAMPLE_RATE as u32 * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        unsafe {
            let device = devices.GetDefaultAudioEndpoint(eCapture, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                // 让系统做重采样和混音，直接拿 16k 单声道
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_DURATION,
                0,
                &format,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self { client, capture })
        }
    }

    /// 取走缓冲区里现有的全部样本。
    fn drain(&self, out: &mut Vec<f32>) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let take = (frames as usize).min(MAX_SAMPLES.saturating_sub(out.len()));
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    out.extend(std::iter::repeat_n(0.0, take));
                } else {
                    // 按字节读，不对缓冲区对齐做假设
                    let bytes = std::slice::from_raw_parts(data.cast_const(), take * 2);
                    out.extend(
                        bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&b| f32::from(i16::from_le_bytes(b)) / 32768.0),
                    );
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

pub fn run(rx: Receiver<Cmd>, tx: Sender<Vec<f32>>, ui: Ui) {
    // 本线程用 COM 直到进程结束，不需要 CoUninitialize
    let devices: Result<IMMDeviceEnumerator> = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    };
    let devices = match devices {
        Ok(d) => d,
        Err(e) => {
            ui.quit();
            super::error_box(&format!("无法访问音频设备：{e}"));
            return;
        }
    };

    while let Ok(cmd) = rx.recv() {
        if matches!(cmd, Cmd::Start) {
            // 返回 true：收尾阶段又按下了，马上开始下一段
            while record(&devices, &rx, &tx, ui) {}
        }
    }
}

fn record(
    devices: &IMMDeviceEnumerator,
    rx: &Receiver<Cmd>,
    tx: &Sender<Vec<f32>>,
    ui: Ui,
) -> bool {
    let mut samples = Vec::with_capacity(10 * SAMPLE_RATE);
    let (mut stream, mut failure) = match Stream::open(devices) {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(e.code().0)),
    };
    let mut deadline: Option<Instant> = None;
    let mut restart = false;

    loop {
        let wait = deadline.map_or(POLL, |d| {
            d.saturating_duration_since(Instant::now()).min(POLL)
        });
        match rx.recv_timeout(wait) {
            Ok(Cmd::Finish) => deadline = Some(Instant::now() + TAIL),
            // 短按时打开失败也不提示：用户只是想切换大小写
            Ok(Cmd::Cancel) => return false,
            Ok(Cmd::Start) => restart = true,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return false,
        }
        if let Some(s) = &stream {
            if let Err(e) = s.drain(&mut samples) {
                // 设备中途拔掉：保留已经录到的部分，等松手
                failure = Some(e.code().0);
                stream = None;
            }
        }
        if restart || deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
    }
    drop(stream);

    if samples.is_empty() {
        if let Some(code) = failure {
            ui.notice(Notice::MicFailed, code);
        }
    } else if samples.len() > SAMPLE_RATE / 2 && samples.iter().all(|&s| s == 0.0) {
        // 全是数字零：硬件静音键，或隐私设置不允许桌面应用用麦克风
        ui.notice(Notice::MicSilent, 0);
    } else {
        ui.busy(true);
        let _ = tx.send(samples);
    }
    restart
}
