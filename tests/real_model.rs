//! 用真实模型跑一遍识别链路。设置 CAPSLOCKVOICE_MODEL_DIR（模型目录）和
//! CAPSLOCKVOICE_WAV_DIR（SenseVoice 模型包里的 test_wavs）后生效。

use capslockvoice::asr::{Asr, SAMPLE_RATE};

fn read_wav(path: &str) -> Vec<f32> {
    let wave = sherpa_onnx::Wave::read(path).unwrap_or_else(|| panic!("读不到 {path}"));
    assert_eq!(wave.sample_rate() as usize, SAMPLE_RATE);
    wave.samples().to_vec()
}

fn noise(len: usize, amplitude: f32) -> Vec<f32> {
    let mut seed = 0x1234_5678u32;
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed as f32 / u32::MAX as f32 - 0.5) * 2.0 * amplitude
        })
        .collect()
}

#[test]
fn end_to_end() {
    let (Ok(models), Ok(wavs)) = (
        std::env::var("CAPSLOCKVOICE_MODEL_DIR"),
        std::env::var("CAPSLOCKVOICE_WAV_DIR"),
    ) else {
        eprintln!("跳过：未设置 CAPSLOCKVOICE_MODEL_DIR / CAPSLOCKVOICE_WAV_DIR");
        return;
    };
    let mut asr = Asr::load(&models, 2).expect("加载模型");

    let zh = read_wav(&format!("{wavs}/zh.wav"));
    let en = read_wav(&format!("{wavs}/en.wav"));

    let text = asr.transcribe(zh.clone());
    println!("zh: {text}");
    assert!(text.contains("时间早上"), "{text}");

    let text = asr.transcribe(en.clone());
    println!("en: {text}");
    assert!(text.to_lowercase().contains("tribal"), "{text}");

    // 小音量
    let quiet: Vec<f32> = zh.iter().map(|x| x * 0.05).collect();
    let text = asr.transcribe(quiet);
    println!("quiet: {text}");
    assert!(text.contains("时间早上"), "{text}");

    // 静音、底噪、空输入、极短输入：什么都不能打出来
    for (name, audio) in [
        ("empty", Vec::new()),
        ("tiny", vec![0.0; 10]),
        ("silence", vec![0.0; 3 * SAMPLE_RATE]),
        ("noise", noise(3 * SAMPLE_RATE, 0.01)),
        ("loud noise", noise(3 * SAMPLE_RATE, 0.3)),
    ] {
        let text = asr.transcribe(audio);
        assert!(text.is_empty(), "{name}: {text:?}");
    }

    // 超长录音要分段，且首尾内容都在
    let mut long = Vec::new();
    for _ in 0..8 {
        long.extend_from_slice(&zh);
        long.extend(std::iter::repeat_n(0.0, SAMPLE_RATE));
    }
    let text = asr.transcribe(long.clone());
    println!("long ({}s): {text}", long.len() / SAMPLE_RATE);
    assert_eq!(text.matches("时间早上").count(), 8, "{text}");
}
