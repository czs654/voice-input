//! 语音输入配置（复用 %LOCALAPPDATA%\qwen-voice\语音输入\config.json）。
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub api_key: String,
    pub asr_model: String,
    pub language_hints: Vec<String>,
    pub capture_rate: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub input_device: Option<u32>,
    pub max_seconds: u32,
    pub auto_paste: bool,
    pub history: bool,
    pub polish: bool,
    pub polish_mode: String,
    pub polish_model: String,
    pub polish_temperature: f32,
    pub polish_skip_chars: usize,
    pub save_audio: bool,
    pub keep_takes: usize,
}

pub fn config_path() -> PathBuf {
    if let Ok(v) = std::env::var("VOICE_CONFIG") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    let local = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(local).join("qwen-voice").join("语音输入").join("config.json")
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let p = config_path();
        if !p.exists() {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tpl = serde_json::json!({
                "api_key": "",
                "trigger": "alt_r",
                "mode": "tap",
                "asr_model": "qwen-audio-3.1-realtime-flash",
                "asr_mode": "stream",
                "sample_rate": 16000,
                "channels": 1,
                "capture_rate": "auto",
                "max_seconds": 300,
                "input_device": 0,
                "language_hints": ["zh", "en"],
                "polish": true,
                "polish_mode": "local",
                "polish_model": "deepseek-v4.1-flash",
                "polish_temperature": 0.3,
                "polish_skip_chars": 22,
                "auto_paste": true,
                "history": true,
                "save_audio": true,
                "keep_takes": 20,
                "remote": {
                    "enabled": true,
                    "keys": ["0x74"],
                    "mode": "hold"
                }
            });
            let _ = std::fs::write(&p, serde_json::to_string_pretty(&tpl).unwrap_or_default());
        }
        let s = std::fs::read_to_string(&p).map_err(|e| format!("读取 {}: {}", p.display(), e))?;
        let v: serde_json::Value = serde_json::from_str(&s).map_err(|e| format!("解析 config: {e}"))?;
        let capture_rate = match v.get("capture_rate") {
            Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(48000) as u32,
            _ => 48000, // "auto"
        };
        let input_device = v.get("input_device").and_then(|x| {
            if let Some(n) = x.as_u64() { Some(n as u32) } else { None }
        });
        Ok(Config {
            api_key: {
                let from_env = std::env::var("DASHSCOPE_API_KEY").ok().unwrap_or_default();
                if from_env.trim().is_empty() {
                    v.get("api_key").and_then(|x| x.as_str()).unwrap_or("").to_string()
                } else {
                    from_env
                }
            },
            asr_model: v.get("asr_model").and_then(|x| x.as_str()).unwrap_or("qwen-audio-3.1-realtime-flash").to_string(),
            language_hints: v.get("language_hints")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|y| y.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default(),
            capture_rate,
            sample_rate: v.get("sample_rate").and_then(|x| x.as_u64()).unwrap_or(16000) as u32,
            channels: v.get("channels").and_then(|x| x.as_u64()).unwrap_or(1) as u16,
            input_device,
            max_seconds: v.get("max_seconds").and_then(|x| x.as_u64()).unwrap_or(300) as u32,
            auto_paste: v.get("auto_paste").and_then(|x| x.as_bool()).unwrap_or(true),
            history: v.get("history").and_then(|x| x.as_bool()).unwrap_or(true),
            polish: v.get("polish").and_then(|x| x.as_bool()).unwrap_or(true),
            polish_mode: std::env::var("VOICE_POLISH_MODE").ok().filter(|x| !x.is_empty())
                .unwrap_or_else(|| v.get("polish_mode").and_then(|x| x.as_str()).unwrap_or("local").to_string()),
            polish_model: v.get("polish_model").and_then(|x| x.as_str()).unwrap_or("deepseek-v4.1-flash").to_string(),
            polish_temperature: v.get("polish_temperature").and_then(|x| x.as_f64()).unwrap_or(0.3) as f32,
            polish_skip_chars: v.get("polish_skip_chars").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
            save_audio: v.get("save_audio").and_then(|x| x.as_bool()).unwrap_or(true),
            keep_takes: v.get("keep_takes").and_then(|x| x.as_u64()).unwrap_or(20) as usize,
        })
    }
}

impl Config {
    /// API Key 是否填了真值（过滤模板占位符）
    pub fn api_key_ok(&self) -> bool {
        let t = self.api_key.trim();
        !t.is_empty()
            && !t.contains("YOUR_")
            && !t.to_ascii_uppercase().contains("PLACEHOLDER")
            && !t.contains("在这里")
            && t.len() >= 12
    }
}
