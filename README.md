# 语音输入（Voice Input）

按住说话 → 实时语音识别 → 自动粘贴到当前输入框的 Windows 桌面工具。纯 Rust 实现（手写 WSS 客户端 + waveIn 采集 + 63-tap FIR 降采样 + Win32 分层窗口胶囊 UI），常驻私有内存约 4 MB（Python 版约 530 MB），单 exe 约 1 MB。

![语音输入胶囊](docs/images/voice-input-pill.png)

## 下载（免编译）

到 [Releases](https://github.com/czs654/voice-input/releases/latest) 下载 **`voice_input.exe`**，双击运行（单文件）。首次运行会自动生成配置模板并提示填写阿里云百炼 API Key，见下方「API Key 配置」。

## 功能

- **触发**：按住 **右 Alt** 或遥控器语音键（默认 `F5`，可配）说话，松开结束
- **实时识别**：阿里云百炼 DashScope 实时 ASR（默认 `qwen-audio-3.1-realtime-flash`），WebSocket 流式上传 16 kHz PCM，松手后提交并等待最终文本
- **自动粘贴**：识别完成后写入剪贴板并向当前窗口发送 `Ctrl+V`；Chromium / Electron 窗口（如微信等）粘贴前可选调用 UIA 焦点助手把焦点送回输入框
- **胶囊 UI**：52 px 高、宽度 300~520 随文字自适应、5 条电平柱、淡入淡出
  - 录音中：点左侧 **X** 或按 **Esc** 取消（Esc 会被拦截，不误关前台程序）；点右侧 **✓** 立即结束并识别
  - 结果为空：显示 `没听清，再说一遍`，不粘贴
- **润色**：`polish_mode` = `local`（默认，正则去语气词/中英补空格/去叠字，零耗时）/ `off` / `llm`（调 DashScope 兼容接口，失败自动回退原文）
- **录音存档**：`save_audio: true` 时每次保存 `%LOCALAPPDATA%\qwen-voice\takes\YYYYMMDD_HHMMSS.wav`（16k 单声道），只保留最近 `keep_takes` 个
- **历史记录**：`%LOCALAPPDATA%\qwen-voice\语音输入\_history.jsonl`
- 单实例互斥 `Local\QwenVoiceRust`；心跳写 `%LOCALAPPDATA%\qwen-voice\heartbeat.json`（供看门狗判活）

## 系统要求

- Windows 10 1809+ / Windows 11 x64
- Rust stable（`native-tls` 在 Windows 上走系统 schannel，纯 Rust，无需 C 编译器）
- 麦克风输入设备（或虚拟声卡 `CABLE Output`，配合遥控器语音键时）
- **阿里云百炼（DashScope）API Key**（实时识别用）

## 构建

```bat
cargo build --release
```

产物：`target\release\voice_input.exe`。或运行 `build.bat`：编译 + 用 `tools\embed_icon.py` 嵌 `assets\mic.ico` 图标。

## API Key 配置（首次运行必看）

1. 打开阿里云百炼控制台：<https://bailian.console.aliyun.com/> → 开通服务 → **API-KEY 管理** → 创建 API Key（`sk-...`）
   - 新账号通常有免费额度；用尽后需在控制台开通付费或换有额度的模型
2. 启动 `voice_input.exe`，首次运行会自动生成配置模板：
   `%LOCALAPPDATA%\qwen-voice\语音输入\config.json`（`api_key` 为空）
3. **如果没填 Key**：不会去连网，而是弹出胶囊提示 `未配置 API Key：请编辑 config.json`，日志里写出配置文件完整路径，约 6 秒后退出（退出码 1）
4. 把 `api_key` 改为你的 Key；或者设置环境变量 `DASHSCOPE_API_KEY`（优先生效）
5. 验证：`voice_input.exe --ws-test`（DashScope 握手自检，需已填 Key）

完整字段见 [`config.example.json`](config.example.json)。**请勿把填好 Key 的 `config.json` 提交到 Git**（`.gitignore` 已忽略）。

## 配置说明

配置文件：`%LOCALAPPDATA%\qwen-voice\语音输入\config.json`（首次运行自动生成）

| 字段 | 说明 |
|---|---|
| `api_key` | DashScope API Key，留空则读取环境变量 `DASHSCOPE_API_KEY` |
| `asr_model` | 实时识别模型，默认 `qwen-audio-3.1-realtime-flash` |
| `language_hints` | 语言提示，如 `["zh"]` |
| `input_device` | 输入设备号（MME 列表，`1` 通常为虚拟声卡 `CABLE Output`；`0` 为系统默认） |
| `trigger_keys` | 触发键，默认右 Alt + `F5`（遥控器语音键） |
| `polish_mode` / `polish_model` | `local` / `off` / `llm`，及 LLM 模型名 |
| `save_audio` / `keep_takes` | 是否保存录音 wav 及保留个数 |
| `auto_paste` | 识别后是否自动粘贴，默认 true |

## 自检参数

| 参数 | 作用 |
|---|---|
| `--audio-test 2` | 录 2 秒，打印块数 / 采样数（检查输入设备） |
| `--ws-test` | DashScope 实时 ASR WebSocket 握手自检 |
| `--polish-test "文本" local\|llm` | 测试润色输出 |

## 数据与隐私

- 语音识别会把录音音频流式发送到阿里云 DashScope（需你自行申请并配置 Key）；如启用 `llm` 润色，识别文本会发到同一服务的兼容接口。
- 录音存档（如开启）、历史、日志都在本机 `%LOCALAPPDATA%\qwen-voice\`。
- 本仓库不包含任何 Key、配置、日志或录音文件。

## 已知限制

- 只在 Windows 10/11 x64 上验证
- 可选 UIA 焦点助手脚本不在本仓库内：若 `%LOCALAPPDATA%\qwen-voice\遥控器映射\remote_mapper.py`（或环境变量 `VOICE_UIA_HELPER` 指定的脚本）存在，Chromium 窗口粘贴前会调用它；不存在时直接 Ctrl+V，普通 Win32 输入框正常可用
- 只有 DashScope 实时 ASR 一条链路，无离线识别

## License

MIT，见 [LICENSE](LICENSE)。
