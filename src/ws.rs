//! 极简 WebSocket over TLS 客户端（DashScope realtime）。
//! 只实现客户端必需：握手、发送 masked 文本帧、接收文本/close/ping。
//! 接收端自带字节缓冲，每次只做「能读多少读多少」的非阻塞读，
//! 半包留在缓冲里等下次拼接，绝不丢字节。
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;

struct Frame {
    fin: bool,
    op: u8,
    payload: Vec<u8>,
}

pub struct WsClient {
    tls: native_tls::TlsStream<TcpStream>,
    buf: Vec<u8>,
    frag: Vec<u8>,
    pending: VecDeque<String>,
}

fn rand_mask() -> [u8; 4] {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let pid = std::process::id() as u128;
    let x = ns ^ (pid << 32) ^ 0x9e3779b97f4a7c15u128;
    [
        (x & 0xff) as u8,
        ((x >> 8) & 0xff) as u8,
        ((x >> 16) & 0xff) as u8,
        ((x >> 24) & 0xff) as u8,
    ]
}

fn parse_frames(buf: &mut Vec<u8>) -> Vec<Frame> {
    let mut frames = Vec::new();
    loop {
        if buf.len() < 2 {
            break;
        }
        let fin = buf[0] & 0x80 != 0;
        let op = buf[0] & 0x0f;
        let masked = buf[1] & 0x80 != 0;
        let mut len = (buf[1] & 0x7f) as usize;
        let mut idx = 2usize;
        if len == 126 {
            if buf.len() < 4 {
                break;
            }
            len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            idx = 4;
        } else if len == 127 {
            if buf.len() < 10 {
                break;
            }
            let mut a = [0u8; 8];
            a.copy_from_slice(&buf[2..10]);
            len = u64::from_be_bytes(a) as usize;
            idx = 10;
        }
        let mut mask = None;
        if masked {
            if buf.len() < idx + 4 {
                break;
            }
            mask = Some([buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]]);
            idx += 4;
        }
        if buf.len() < idx + len {
            break;
        }
        let mut payload = buf[idx..idx + len].to_vec();
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        buf.drain(..idx + len);
        frames.push(Frame { fin, op, payload });
    }
    frames
}

impl WsClient {
    pub fn connect(url_ws: &str, path_and_query: &str, headers: &[(&str, String)]) -> Result<WsClient, String> {
        if !url_ws.starts_with("wss://") {
            return Err("only wss supported".into());
        }
        let host = url_ws.trim_start_matches("wss://").trim_end_matches('/');
        let tcp = TcpStream::connect((host, 443)).map_err(|e| format!("tcp connect: {e}"))?;
        tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
        tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
        tcp.set_nodelay(true).ok();
        let connector = native_tls::TlsConnector::new().map_err(|e| format!("tls init: {e}"))?;
        let mut tls = connector.connect(host, tcp).map_err(|e| format!("tls handshake: {e}"))?;

        let mask = rand_mask();
        let key = base64::engine::general_purpose::STANDARD.encode(mask);
        let mut req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n",
            path_and_query, host, key
        );
        for (k, v) in headers {
            req.push_str(&format!("{}: {}\r\n", k, v));
        }
        req.push_str("\r\n");
        tls.write_all(req.as_bytes()).map_err(|e| format!("handshake write: {e}"))?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = tls.read(&mut tmp).map_err(|e| format!("handshake read: {e}"))?;
            if n == 0 {
                return Err("handshake closed".into());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                if pos > 8192 {
                    return Err("handshake header too large".into());
                }
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                let status = head.lines().next().unwrap_or("");
                if !status.contains("101") {
                    return Err(format!("ws handshake failed: {} ({})", status, head.chars().take(300).collect::<String>()));
                }
                let rest = buf[pos + 4..].to_vec();
                // 握手后切到短超时轮询；半包由内部缓冲拼接，不丢字节
                tls.get_ref().set_read_timeout(Some(Duration::from_millis(15))).ok();
                return Ok(WsClient { tls, buf: rest, frag: Vec::new(), pending: VecDeque::new() });
            }
        }
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= 0xFFFF {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = rand_mask();
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.tls.write_all(&frame).map_err(|e| format!("ws write: {e}"))
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes())
    }

    /// 读取等待最多 wait_ms 毫秒，返回这段时间内收到的完整文本消息（可能为空）。
    /// 半包留在内部缓冲，下次调用继续拼；错误时返回 Err。
    pub fn recv_some(&mut self, wait_ms: u64) -> Result<Vec<String>, String> {
        let mut out: Vec<String> = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let frames = parse_frames(&mut self.buf);
            for f in frames {
                match f.op {
                    0x1 | 0x0 => {
                        if f.op == 0x1 {
                            self.frag.clear();
                        }
                        self.frag.extend_from_slice(&f.payload);
                        if f.fin {
                            out.push(String::from_utf8_lossy(&self.frag).to_string());
                            self.frag.clear();
                        }
                    }
                    0x8 => return Err("closed".into()),
                    0x9 => {
                        let _ = self.send_frame(0xA, &f.payload);
                    }
                    0xA => {}
                    _ => {}
                }
            }
            if !out.is_empty() {
                return Ok(out);
            }
            if Instant::now() >= deadline {
                return Ok(out);
            }
            let mut tmp = [0u8; 16384];
            match self.tls.read(&mut tmp) {
                Ok(0) => return Err("closed".into()),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                    return Ok(out);
                }
                Err(e) => return Err(format!("ws read: {e}")),
            }
        }
    }

    /// 阻塞取一条消息（最多 6 秒），供 --ws-test 等同步场景使用。
    pub fn recv_text(&mut self) -> Result<String, String> {
        if let Some(t) = self.pending.pop_front() {
            return Ok(t);
        }
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let v = self.recv_some(30)?;
            for (i, t) in v.into_iter().enumerate() {
                if i == 0 {
                    return Ok(t);
                }
                self.pending.push_back(t);
            }
            if Instant::now() >= deadline {
                return Err("recv timeout".into());
            }
        }
    }
}
