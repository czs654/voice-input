mod audio;
mod config;
mod core;
mod ws;

use std::sync::mpsc;
use std::time::{Duration, Instant};

fn ws_test(cfg: &config::Config) {
    let url = "wss://dashscope.aliyuncs.com";
    let path = format!("/api-ws/v1/realtime?model={}", cfg.asr_model);
    let headers = vec![
        ("Authorization", format!("bearer {}", cfg.api_key)),
        ("OpenAI-Beta", "realtime=v1".to_string()),
    ];
    let t0 = Instant::now();
    match ws::WsClient::connect(url, &path, &headers) {
        Err(e) => {
            println!("WS connect ERR: {e}");
            std::process::exit(1);
        }
        Ok(mut c) => {
            println!("WS connected in {}ms", t0.elapsed().as_millis());
            match c.recv_text() {
                Ok(t) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::Value::Null);
                    println!("first event: type={} raw={}", v.get("type").and_then(|x| x.as_str()).unwrap_or("?"), t.chars().take(160).collect::<String>());
                }
                Err(e) => {
                    println!("recv session.created ERR: {e}");
                    std::process::exit(1);
                }
            }
            let lang = if cfg.language_hints.is_empty() || cfg.language_hints.iter().any(|x| x == "zh") {
                "zh"
            } else {
                cfg.language_hints[0].as_str()
            };
            let upd = serde_json::json!({
                "type": "session.update",
                "session": {
                    "modalities": ["text"],
                    "input_audio_format": "pcm16",
                    "turn_detection": serde_json::Value::Null,
                    "input_audio_transcription": {"language": lang}
                }
            });
            let t1 = Instant::now();
            if let Err(e) = c.send_text(&upd.to_string()) {
                println!("send session.update ERR: {e}");
                std::process::exit(1);
            }
            match c.recv_text() {
                Ok(t) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::Value::Null);
                    println!("session.update reply in {}ms: type={}", t1.elapsed().as_millis(), v.get("type").and_then(|x| x.as_str()).unwrap_or("?"));
                    if v.get("type").and_then(|x| x.as_str()) != Some("session.updated") {
                        println!("raw={}", t.chars().take(200).collect::<String>());
                    }
                }
                Err(e) => {
                    println!("recv session.updated ERR: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
}

fn audio_test(cfg: &config::Config, secs: f64) {
    println!("input devices:");
    for (i, name) in audio::list_devices() {
        println!("  [{}] {}", i, name);
    }
    let raw = cfg.input_device.unwrap_or(1);
    // PortAudio 的 MME 列表比 waveIn 多一项 0='Microsoft 声音映射器 - Input'
    let dev = if raw == 0 { u32::MAX } else { raw - 1 };
    println!("using waveIn device {} (config input_device={:?})", dev, cfg.input_device);
    let (tx, rx) = mpsc::channel::<Vec<i16>>();
    let cap = match audio::start(dev, cfg.capture_rate, 4800, move |blk| {
        let _ = tx.send(blk.to_vec());
    }) {
        Ok(c) => c,
        Err(e) => {
            println!("audio start ERR: {e}");
            std::process::exit(1);
        }
    };
    let mut dec = audio::Decimator::new((cfg.capture_rate / cfg.sample_rate).max(1) as usize, 63);
    let mut out16: Vec<f32> = Vec::new();
    let start = Instant::now();
    let mut blocks = 0;
    while start.elapsed().as_secs_f64() < secs {
        if let Ok(blk) = rx.recv_timeout(Duration::from_millis(300)) {
            blocks += 1;
            let floats: Vec<f32> = blk.iter().map(|&v| v as f32 / 32768.0).collect();
            out16.extend(dec.push(&floats));
        }
    }
    drop(cap);
    let peak = out16.iter().fold(0f32, |a, &v| a.max(v.abs()));
    let sumsq: f32 = out16.iter().map(|v| v * v).sum();
    let rms = if out16.is_empty() { 0.0 } else { (sumsq / out16.len() as f32).sqrt() };
    println!("captured {} blocks, {} samples @16k ({:.2}s), peak={:.4} rms={:.4}",
        blocks, out16.len(), out16.len() as f64 / 16000.0, peak, rms);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match config::Config::load() {
        Ok(c) => c,
        Err(e) => {
            println!("config ERR: {e}");
            std::process::exit(2);
        }
    };
    if args.iter().any(|a| a == "--ws-test") {
        ws_test(&cfg);
    } else if let Some(pos) = args.iter().position(|a| a == "--polish-test") {
        let text = args.get(pos + 1).cloned().unwrap_or_default();
        let mode = args.get(pos + 2).cloned().unwrap_or_else(|| "llm".to_string());
        let mut c = cfg.clone();
        c.polish_mode = mode.clone();
        let out = core::polish_for_test(&c, &text);
        println!("mode={} in={:?}\n      out={:?}", mode, text, out);
    } else if let Some(pos) = args.iter().position(|a| a == "--audio-test") {
        let secs = args.get(pos + 1).and_then(|s| s.parse().ok()).unwrap_or(2.0);
        audio_test(&cfg, secs);
    } else {
        std::process::exit(core::run(cfg));
    }
}
