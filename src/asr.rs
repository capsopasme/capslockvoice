//! SenseVoice 识别 + Silero VAD。
//!
//! 按住说话时起止点由用户决定，VAD 只做两件事：
//! 1. 门限：整段没有人声就什么都不输出（SenseVoice 对静音/噪声会编出“嗯。”之类的字）。
//! 2. 超长录音时，在静音处切段。
//!
//! 短录音整段送识别，不做首尾裁剪，避免把轻声的首字尾字切掉。
//!
//! 麦克风音量偏小时先做放大：实测不放大的话，小音量的单字大多会被 VAD 当成静音。

use std::ops::Range;
use std::path::Path;

use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, SileroVadModelConfig, VadModelConfig,
    VoiceActivityDetector,
};

pub const SAMPLE_RATE: usize = 16_000;
/// 单次录音上限（秒）。
pub const MAX_RECORD_SECS: usize = 120;
/// 单次送进 SenseVoice 的上限。实测整段超过十几秒会漏字（30 秒一段时明显），
/// 10 秒以内稳定；限长同时也限住了 onnxruntime 内存池的峰值。
const MAX_CHUNK: usize = 10 * SAMPLE_RATE;
const VAD_WINDOW: usize = 512;
/// 实测 "zh" 在短句和中英混说上比 "auto" 稳（短词不会被猜成别的语种），纯英文整句照常输出英文。
const LANGUAGE: &str = "zh";
const TARGET_LEVEL: f32 = 0.1;
const MAX_GAIN: f32 = 20.0;
/// 估计语音电平时跳过的最响窗口数（20ms 一个），用来排除按键咔哒声。
const TRANSIENT_WINDOWS: usize = 4;

const MODEL_FILE: &str = "model.int8.onnx";
const TOKENS_FILE: &str = "tokens.txt";
const VAD_FILE: &str = "silero_vad.onnx";

pub struct Asr {
    recognizer: OfflineRecognizer,
    vad: VoiceActivityDetector,
}

impl Asr {
    /// `dir` 建议用纯 ASCII 的相对路径：底层库在 Windows 上处理不好中文路径。
    pub fn load(dir: &str, threads: i32) -> Result<Self, String> {
        let file = |name: &str| -> Result<String, String> {
            let path = format!("{dir}/{name}");
            if Path::new(&path).is_file() {
                Ok(path)
            } else {
                Err(format!("缺少模型文件：{path}"))
            }
        };

        let mut config = OfflineRecognizerConfig::default();
        config.model_config.sense_voice.model = Some(file(MODEL_FILE)?);
        config.model_config.sense_voice.language = Some(LANGUAGE.into());
        config.model_config.sense_voice.use_itn = true;
        config.model_config.tokens = Some(file(TOKENS_FILE)?);
        config.model_config.num_threads = threads;
        config.model_config.provider = Some("cpu".into());
        let recognizer = OfflineRecognizer::create(&config).ok_or("SenseVoice 模型加载失败")?;

        let vad_config = VadModelConfig {
            silero_vad: SileroVadModelConfig {
                model: Some(file(VAD_FILE)?),
                // 偏宽松：按住说话时误判为静音比误判为有声代价大
                threshold: 0.3,
                min_silence_duration: 0.3,
                min_speech_duration: 0.1,
                window_size: VAD_WINDOW as i32,
                max_speech_duration: 18.0,
            },
            sample_rate: SAMPLE_RATE as i32,
            num_threads: 1,
            provider: Some("cpu".into()),
            ..Default::default()
        };
        let vad = VoiceActivityDetector::create(&vad_config, (MAX_RECORD_SECS + 2) as f32)
            .ok_or("VAD 模型加载失败")?;

        let asr = Self { recognizer, vad };
        // 预热：第一次推理要分配内存，放到启动时做掉
        asr.decode(&[0.0; SAMPLE_RATE]);
        Ok(asr)
    }

    /// 16 kHz 单声道 → 文本。没有人声时返回空串。
    pub fn transcribe(&mut self, mut samples: Vec<f32>) -> String {
        boost(&mut samples);
        let samples = &samples[..];
        let speech = self.speech_spans(samples);
        let mut out = String::new();
        for chunk in plan_chunks(samples, &speech, MAX_CHUNK) {
            append_text(&mut out, &self.decode(&samples[chunk]));
        }
        out
    }

    fn speech_spans(&mut self, samples: &[f32]) -> Vec<Range<usize>> {
        self.vad.reset();
        self.vad.clear();
        let mut spans = Vec::new();
        for window in samples.chunks(VAD_WINDOW) {
            self.vad.accept_waveform(window);
            self.drain_vad(samples.len(), &mut spans);
        }
        self.vad.flush();
        self.drain_vad(samples.len(), &mut spans);
        spans
    }

    fn drain_vad(&mut self, total: usize, spans: &mut Vec<Range<usize>>) {
        while let Some(segment) = self.vad.front() {
            let start = (segment.start().max(0) as usize).min(total);
            let end = (start + segment.n().max(0) as usize).min(total);
            drop(segment);
            self.vad.pop();
            if end > start {
                spans.push(start..end);
            }
        }
    }

    fn decode(&self, samples: &[f32]) -> String {
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE as i32, samples);
        self.recognizer.decode(&stream);
        stream.get_result().map(|r| r.text).unwrap_or_default()
    }
}

/// 音量归一化，只放大不缩小。语音电平取第 5 响的 20ms 窗口的 RMS（去直流）。
///
/// 跳过的是固定个数而不是比例：按住停几秒只说一个字时，语音占不到整段的 5%，
/// 按分位数取会取到底噪，把人声放大 20 倍削成方波。
pub fn boost(samples: &mut [f32]) {
    let mut levels: Vec<f32> = samples
        .chunks(SAMPLE_RATE / 50)
        .map(|w| {
            let n = w.len() as f32;
            let mean = w.iter().sum::<f32>() / n;
            (w.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / n).sqrt()
        })
        .collect();
    if levels.is_empty() {
        return;
    }
    let skip = TRANSIENT_WINDOWS.min(levels.len() / 4);
    let index = levels.len() - 1 - skip;
    let level = *levels.select_nth_unstable_by(index, f32::total_cmp).1;
    if level > 0.0 && level < TARGET_LEVEL {
        let gain = (TARGET_LEVEL / level).min(MAX_GAIN);
        for x in samples {
            *x = (*x * gain).clamp(-1.0, 1.0);
        }
    }
}

/// 把整段录音切成不超过 `max` 的连续片段，切点优先取窗口内**最长**停顿的中点
/// （最可能是句子边界），实在没有停顿就取后段能量最低处。只返回含有语音的片段。
pub fn plan_chunks(samples: &[f32], speech: &[Range<usize>], max: usize) -> Vec<Range<usize>> {
    let total = samples.len();
    // (停顿中点, 停顿长度)
    let gaps: Vec<(usize, usize)> = speech
        .windows(2)
        .filter(|w| w[1].start >= w[0].end)
        .map(|w| {
            let len = w[1].start - w[0].end;
            (w[0].end + len / 2, len)
        })
        .collect();

    let mut chunks = Vec::new();
    let mut start = 0;
    while start < total {
        let end = if total - start <= max {
            total
        } else {
            let limit = start + max;
            gaps.iter()
                // 太靠前的切点会切出碎片
                .filter(|(mid, _)| *mid >= start + max / 3 && *mid <= limit)
                .max_by_key(|(mid, len)| (*len, *mid))
                .map(|&(mid, _)| mid)
                .unwrap_or_else(|| quietest_point(samples, limit - max / 5, limit))
        };
        if speech.iter().any(|s| s.start < end && s.end > start) {
            chunks.push(start..end);
        }
        start = end;
    }
    chunks
}

/// `[from, to)` 内能量最低的 100ms 窗口的中点。
fn quietest_point(samples: &[f32], from: usize, to: usize) -> usize {
    let window = (SAMPLE_RATE / 10).min(to - from).max(1);
    let energy = |i: usize| -> f32 { samples[i..i + window].iter().map(|x| x * x).sum() };
    let best = (from..=to - window)
        .step_by((window / 2).max(1))
        .min_by(|&a, &b| energy(a).total_cmp(&energy(b)))
        .unwrap_or(to - window);
    best + window / 2
}

/// 拼接分段结果：丢掉只有标点的段，英文之间补空格，去掉控制字符（绝不能误发回车）。
pub fn append_text(out: &mut String, piece: &str) {
    let piece: String = piece.chars().filter(|c| !c.is_control()).collect();
    let piece = piece.trim();
    if !piece.chars().any(char::is_alphanumeric) {
        return;
    }
    let ends_ascii = out
        .chars()
        .last()
        .is_some_and(|c| c.is_ascii_alphanumeric() || ".,!?;:".contains(c));
    if ends_ascii && piece.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        out.push(' ');
    }
    out.push_str(piece);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(total: usize, speech: &[Range<usize>], max: usize) -> Vec<Range<usize>> {
        let samples = vec![0.1f32; total];
        let chunks = plan_chunks(&samples, speech, max);
        for c in &chunks {
            assert!(c.start < c.end && c.end <= total && c.len() <= max, "{c:?}");
        }
        for w in chunks.windows(2) {
            assert!(w[0].end <= w[1].start);
        }
        // 语音样本一个不丢
        for s in speech {
            for i in s.clone().step_by(97) {
                assert!(chunks.iter().any(|c| c.contains(&i)), "lost sample {i}");
            }
        }
        chunks
    }

    #[test]
    fn no_speech_means_no_chunk() {
        assert!(check(50_000, &[], 20_000).is_empty());
    }

    #[test]
    fn short_audio_is_kept_whole() {
        let span = 3_000..4_000;
        assert_eq!(
            check(16_000, std::slice::from_ref(&span), 20_000),
            vec![0..16_000]
        );
    }

    #[test]
    fn long_audio_splits_in_the_silence() {
        let chunks = check(40_000, &[0..15_000, 17_000..30_000, 32_000..40_000], 20_000);
        assert_eq!(chunks, vec![0..16_000, 16_000..31_000, 31_000..40_000]);
    }

    #[test]
    fn longest_pause_wins() {
        // 窗口内有两处停顿，切在更长的那处，而不是靠后的那处
        let speech = [0..8_000, 11_000..17_000, 17_500..30_000];
        let chunks = check(30_000, &speech, 20_000);
        assert_eq!(chunks[0], 0..9_500);
    }

    #[test]
    fn continuous_speech_is_still_bounded() {
        let span = 0..100_000;
        check(100_000, std::slice::from_ref(&span), 20_000);
    }

    #[test]
    fn silent_stretch_is_not_decoded() {
        let chunks = check(100_000, &[0..5_000, 95_000..100_000], 20_000);
        assert!(chunks.len() == 2, "{chunks:?}");
    }

    #[test]
    fn boost_raises_quiet_audio_despite_a_click() {
        let mut s: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.3).sin() * 0.01).collect();
        s[100] = 0.9;
        boost(&mut s);
        let peak = s[1_000..].iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!((0.12..0.16).contains(&peak), "{peak}");
        assert!(s.iter().all(|x| x.abs() <= 1.0));
    }

    #[test]
    fn boost_leaves_loud_and_silent_audio_alone() {
        for amplitude in [0.0f32, 0.5] {
            let mut s: Vec<f32> = (0..4_000)
                .map(|i| (i as f32 * 0.3).sin() * amplitude)
                .collect();
            let before = s.clone();
            boost(&mut s);
            assert_eq!(s, before);
        }
        boost(&mut []);
    }

    #[test]
    fn short_word_after_a_long_pause_is_not_clipped() {
        // 5 秒录音：安静底噪里只有 0.25 秒正常音量的人声
        let mut s: Vec<f32> = (0..80_000)
            .map(|i| (i as f32 * 0.7).sin() * 0.002)
            .collect();
        for (i, x) in s.iter_mut().enumerate().skip(70_000).take(4_000) {
            *x = (i as f32 * 0.3).sin() * 0.6;
        }
        let before = s.clone();
        boost(&mut s);
        assert_eq!(s, before);
    }

    #[test]
    fn joining() {
        let mut s = String::new();
        for p in ["Hello.", "  world", "。", "", "你好。", "abc\n"] {
            append_text(&mut s, p);
        }
        assert_eq!(s, "Hello. world你好。abc");
    }
}
