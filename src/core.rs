//! 语音输入 Rust 核心：胶囊 UI + 按住说话 + DashScope 实时转写 + 剪贴板粘贴。
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::windows::ffi::OsStringExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ab_glyph::{Font, FontRef, ScaleFont};
use base64::Engine;
use memmap2::Mmap;
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, POINT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, HGDIOBJ,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::{AttachThreadInput, CreateMutexW, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{keybd_event, GetAsyncKeyState};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW,
    GetClassNameW, GetForegroundWindow, GetMessageW, GetSystemMetrics, IsWindow, PeekMessageW,
    RegisterClassExW, SetForegroundWindow, SetProcessDPIAware, SetWindowsHookExW, ShowWindow,
    TranslateMessage, UpdateLayeredWindow, KBDLLHOOKSTRUCT, MSG, PM_REMOVE, SW_HIDE, SW_SHOW,
    ULW_ALPHA, WH_KEYBOARD_LL, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::audio::{self, Capture, Decimator};
use crate::config::Config;
use crate::ws::WsClient;

pub const PW: u32 = 640;
pub const PH: u32 = 64;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn log_line(msg: &str) {
    let now = chrono::Local::now();
    let line = format!("{}.{:03} {}", now.format("%H:%M:%S"), now.timestamp_subsec_millis(), msg);
    let local = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let p = std::path::PathBuf::from(local).join("qwen-voice").join("voice_rs.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{}", line);
    }
}

// ------------------------------------------------------------------ 胶囊 UI

fn font_face() -> Option<Mmap> {
    for p in ["C:/Windows/Fonts/msyh.ttc", "C:/Windows/Fonts/msyhbd.ttc", "C:/Windows/Fonts/simhei.ttf"] {
        if let Ok(f) = fs::File::open(p) {
            if let Ok(m) = unsafe { Mmap::map(&f) } {
                return Some(m);
            }
        }
    }
    None
}

fn blend_px(pm: &mut Pixmap, x: i32, y: i32, c: Color, cov: f32) {
    if x < 0 || y < 0 || x >= pm.width() as i32 || y >= pm.height() as i32 {
        return;
    }
    let a = (cov * c.alpha()).clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let w = pm.width();
    let idx = (y as u32 * w + x as u32) as usize;
    let px = &mut pm.pixels_mut()[idx];
    let sa = a;
    let da = px.alpha() as f32 / 255.0;
    let oa = sa + da * (1.0 - sa);
    if oa <= 0.0 {
        return;
    }
    let mix = |s: u8, d: u8| -> u8 { (((s as f32 * sa + d as f32 * da * (1.0 - sa)) / oa).round()).clamp(0.0, 255.0) as u8 };
    let r = mix((c.red() * 255.0) as u8, px.red());
    let g = mix((c.green() * 255.0) as u8, px.green());
    let b = mix((c.blue() * 255.0) as u8, px.blue());
    *px = tiny_skia::PremultipliedColorU8::from_rgba(
        ((r as f32) * oa) as u8, ((g as f32) * oa) as u8, ((b as f32) * oa) as u8, (oa * 255.0) as u8,
    ).unwrap_or(*px);
}

fn draw_text(pm: &mut Pixmap, x: f32, y: f32, s: &str, face: &Option<Mmap>, size: f32, color: Color, max_w: f32) {
    let face = match face { Some(f) => f, None => return };
    let font = match FontRef::try_from_slice(&face[..]) { Ok(f) => f, Err(_) => return };
    let pscale = size * font.height_unscaled() / font.units_per_em().unwrap_or(1000.0);
    let sc = font.as_scaled(pscale);
    let baseline = y + (sc.ascent() + sc.descent()) / 2.0;
    let mut pen = x;
    for ch in s.chars() {
        let id = font.glyph_id(ch);
        let adv = sc.h_advance(id);
        if pen + adv > x + max_w {
            break;
        }
        if !ch.is_whitespace() {
            let g = id.with_scale_and_position(pscale, ab_glyph::point(pen, baseline));
            if let Some(og) = font.outline_glyph(g) {
                let b = og.px_bounds();
                let ox = b.min.x.round() as i32;
                let oy = b.min.y.round() as i32;
                og.draw(|gx, gy, cov| blend_px(pm, ox + gx as i32, oy + gy as i32, color, cov));
            }
        }
        pen += adv;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PillKind { Rec, Work, Ok, Err }

const PILL_H: u32 = 52;
const PILL_MIN_W: u32 = 300;
const PILL_MAX_W: u32 = 520;
const BTN_D: f32 = 36.0;
const EDGE: f32 = 8.0;
const ICON_PAD: f32 = 11.0;
const METER_W: f32 = 36.6;
const METER_GAP_TX: f32 = 9.0;
const FONT_PX: f32 = 13.0;
const PILL_BOTTOM_MARGIN: i32 = 96;

const C_BG: (u8, u8, u8) = (0x0E, 0x0E, 0x10);
const C_BG_EDGE: (u8, u8, u8) = (0x2A, 0x2A, 0x2C);
const C_BTN: (u8, u8, u8) = (0x3A, 0x3A, 0x3D);
const C_BTN_DIM: (u8, u8, u8) = (0x26, 0x26, 0x2A);
const C_BTN_OK: (u8, u8, u8) = (0x3D, 0xDC, 0x97);
const C_ICON: (u8, u8, u8) = (0xD6, 0xD6, 0xDA);
const C_ICON_DIM: (u8, u8, u8) = (0x6E, 0x6E, 0x76);
const C_TEXT: (u8, u8, u8) = (0xF2, 0xF2, 0xF4);
const C_TEXT_DIM: (u8, u8, u8) = (0x9A, 0x9A, 0xA2);
const C_TEXT_ERR: (u8, u8, u8) = (0xFF, 0x7A, 0x70);
const C_METER: (u8, u8, u8) = (0xA6, 0xAC, 0xB5);
const C_METER_HOT: (u8, u8, u8) = (0xFF, 0xFF, 0xFF);

fn rgb(c: (u8, u8, u8), a: u8) -> Color {
    Color::from_rgba8(c.0, c.1, c.2, a)
}

fn text_measure(face: &Option<Mmap>, s: &str) -> f32 {
    let face = match face { Some(f) => f, None => return 0.0 };
    let font = match FontRef::try_from_slice(&face[..]) { Ok(f) => f, Err(_) => return 0.0 };
    let pscale = FONT_PX * font.height_unscaled() / font.units_per_em().unwrap_or(1000.0);
    let sc = font.as_scaled(pscale);
    s.chars().map(|ch| sc.h_advance(font.glyph_id(ch))).sum()
}

/// 原版 `_fit_to`：单行、尾部优先，放不下时前面加 "…" 保留最新的话。
fn fit_text(face: &Option<Mmap>, s: &str, avail: f32) -> String {
    if text_measure(face, s) <= avail {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    for start in 1..chars.len() {
        let cand: String = std::iter::once('…').chain(chars[start..].iter().copied()).collect();
        if text_measure(face, &cand) <= avail {
            return cand;
        }
    }
    "…".to_string()
}

fn stroke_line(pm: &mut Pixmap, pts: &[(f32, f32)], color: Color, width: f32) {
    let mut pb = PathBuilder::new();
    if pts.is_empty() {
        return;
    }
    pb.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] {
        pb.line_to(x, y);
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = tiny_skia::Stroke {
            width,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn fill_circle(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, r);
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn fill_rect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    if let Some(r) = tiny_skia::Rect::from_xywh(x, y, w, h) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let path = {
            let mut pb = PathBuilder::new();
            pb.push_rect(r);
            pb.finish()
        };
        if let Some(path) = path {
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

struct Pill {
    hwnd: HWND,
    face: Option<Mmap>,
    visible: bool,
    w: u32,
    h: u32,
    last: Option<Pixmap>,
}

static PILL_CLICK: AtomicU32 = AtomicU32::new(0); // 0 none, 1 = X cancel, 2 = check finish
static PILL_W: AtomicU32 = AtomicU32::new(PILL_MIN_W);
static REC_ACTIVE: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn pill_wndproc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    match msg {
        0x0201 => 0, // WM_LBUTTONDOWN
        0x0202 => {
            // WM_LBUTTONUP：左侧圆钮=取消，右侧圆钮=立即完成
            let x = (lparam & 0xFFFF) as i16 as i32;
            let w = PILL_W.load(Ordering::Relaxed) as i32;
            if (0..=52).contains(&x) {
                PILL_CLICK.store(1, Ordering::Relaxed);
                log_line(&format!("[click] X at x={x} w={w}"));
            } else if x >= w - 52 && x <= w {
                PILL_CLICK.store(2, Ordering::Relaxed);
                log_line(&format!("[click] OK at x={x} w={w}"));
            } else {
                log_line(&format!("[click] ignored x={x} w={w}"));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn kb_hook(code: i32, wparam: usize, lparam: isize) -> isize {
    if code >= 0 && REC_ACTIVE.load(Ordering::Relaxed) && wparam == 0x0100 {
        let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
        if kb.vkCode == 0x1B {
            // 录音中按 Esc：吞掉事件并取消本轮
            PILL_CLICK.store(1, Ordering::Relaxed);
            return 1;
        }
    }
    CallNextHookEx(ptr::null_mut(), code, wparam, lparam)
}

fn pump_messages() {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn install_esc_hook() {
    std::thread::spawn(|| unsafe {
        let h = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), GetModuleHandleW(ptr::null()), 0);
        if h.is_null() {
            log_line("[warn] esc hook install failed");
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {}
    });
}

impl Pill {
    fn new() -> Pill {
        let w = PILL_MIN_W;
        let h = PILL_H;
        let hwnd = unsafe {
            SetProcessDPIAware();
            let inst = GetModuleHandleW(ptr::null());
            let cls = wide("QwenVoiceRustPill");
            let mut wc: WNDCLASSEXW = std::mem::zeroed();
            wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
            wc.hInstance = inst;
            wc.lpfnWndProc = Some(pill_wndproc);
            wc.lpszClassName = cls.as_ptr();
            RegisterClassExW(&wc);
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                cls.as_ptr(), wide("pill").as_ptr(), WS_POPUP,
                0, 0, w as i32, h as i32, ptr::null_mut(), ptr::null_mut(), inst, ptr::null(),
            )
        };
        Pill { hwnd, face: font_face(), visible: false, w, h, last: None }
    }

    fn layout(&self, kind: PillKind, text: &str) -> (u32, String) {
        let mut chrome = 2.0 * (EDGE + BTN_D + ICON_PAD);
        if kind == PillKind::Rec {
            chrome += METER_W + METER_GAP_TX;
        }
        let avail_at_max = PILL_MAX_W as f32 - chrome;
        let fitted = fit_text(&self.face, text, avail_at_max);
        let tw = text_measure(&self.face, &fitted);
        let natural = tw + chrome + 10.0;
        let q = (((natural as i32) + 7) / 8 * 8) as u32;
        let w = q.clamp(PILL_MIN_W, PILL_MAX_W);
        (w, fitted)
    }

    fn render(&mut self, kind: PillKind, text: &str, level: f32) -> Pixmap {
        let (w, fitted) = self.layout(kind, text);
        self.w = w;
        self.h = PILL_H;
        PILL_W.store(w, Ordering::Relaxed);
        let wf = w as f32;
        let hf = PILL_H as f32;
        let mut pm = Pixmap::new(w, PILL_H).unwrap();

        // 胶囊底 + 1px 描边（两端半圆 + 中段矩形）
        let mut pb = PathBuilder::new();
        let r = hf / 2.0;
        pb.push_circle(r, r, r);
        pb.push_circle(wf - r, r, r);
        if let Some(rc) = tiny_skia::Rect::from_xywh(r, 0.0, wf - 2.0 * r, hf) {
            pb.push_rect(rc);
        }
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(rgb(C_BG, 242));
            paint.anti_alias = true;
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            let mut sp = Paint::default();
            sp.set_color(rgb(C_BG_EDGE, 255));
            sp.anti_alias = true;
            let stroke = tiny_skia::Stroke { width: 1.0, ..Default::default() };
            pm.stroke_path(&path, &sp, &stroke, Transform::identity(), None);
        }

        let cy = hf / 2.0;
        let dim = matches!(kind, PillKind::Work);

        // 左侧圆按钮（关闭/放弃）
        let lx = EDGE + BTN_D / 2.0;
        fill_circle(&mut pm, lx, cy, BTN_D / 2.0, rgb(if dim { C_BTN_DIM } else { C_BTN }, 255));
        let ic = rgb(if dim { C_ICON_DIM } else { C_ICON }, 255);
        let k = 5.0;
        stroke_line(&mut pm, &[(lx - k, cy - k), (lx + k, cy + k)], ic, 2.0);
        stroke_line(&mut pm, &[(lx - k, cy + k), (lx + k, cy - k)], ic, 2.0);

        // 右侧圆按钮（录音时是确认，完成时变绿勾）
        let rx = wf - EDGE - BTN_D / 2.0;
        let (fill, tick) = match kind {
            PillKind::Rec => (C_BTN, (0xFF, 0xFF, 0xFF)),
            PillKind::Work => (C_BTN_DIM, C_ICON_DIM),
            PillKind::Ok => (C_BTN_OK, (0x0B, 0x2B, 0x1E)),
            PillKind::Err => (C_BTN_DIM, C_ICON_DIM),
        };
        fill_circle(&mut pm, rx, cy, BTN_D / 2.0, rgb(fill, 255));
        stroke_line(
            &mut pm,
            &[(rx - 6.0, cy + 0.5), (rx - 1.5, cy + 5.0), (rx + 6.5, cy - 5.5)],
            rgb(tick, 255),
            2.2,
        );

        // 录音时的五条电平柱（紧贴右侧按钮左边，中间最高）
        if kind == PillKind::Rec {
            let weights = [0.36f32, 0.74, 1.0, 0.74, 0.36];
            let bw = 4.6f32;
            let gap = 3.4f32;
            let total = 5.0 * bw + 4.0 * gap;
            let x0 = wf - (EDGE + BTN_D + ICON_PAD) - total;
            let lv = level.clamp(0.0, 1.0);
            let col = rgb(if lv > 0.55 { C_METER_HOT } else { C_METER }, 255);
            for (i, wt) in weights.iter().enumerate() {
                let bh = 4.0 + 36.0 * wt * lv;
                let x = x0 + i as f32 * (bw + gap);
                fill_rect(&mut pm, x, cy - bh / 2.0, bw, bh, col);
            }
        }

        // 文本
        let tx = EDGE + BTN_D + ICON_PAD;
        let avail = (wf - (2.0 * (EDGE + BTN_D + ICON_PAD)) - 4.0).max(20.0);
        let tcolor = match kind {
            PillKind::Rec | PillKind::Ok => C_TEXT,
            PillKind::Work => C_TEXT_DIM,
            PillKind::Err => C_TEXT_ERR,
        };
        draw_text(&mut pm, tx, cy, &fitted, &self.face, FONT_PX, rgb(tcolor, 255), avail);
        pm
    }

    unsafe fn paint(&self, pm: &Pixmap, alpha: u8) {
        if self.hwnd.is_null() {
            return;
        }
        let sw = GetSystemMetrics(0);
        let sh = GetSystemMetrics(1);
        let x = ((sw - self.w as i32) / 2).max(0);
        let y = (sh - self.h as i32 - PILL_BOTTOM_MARGIN).max(0);
        let dc = CreateCompatibleDC(ptr::null_mut());
        if dc.is_null() { return; }
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: self.w as i32,
            biHeight: -(self.h as i32),
            biPlanes: 1, biBitCount: 32, biCompression: 0,
            ..std::mem::zeroed()
        };
        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let dib = CreateDIBSection(dc, &bmi, 0, &mut bits, ptr::null_mut(), 0);
        if dib.is_null() { DeleteDC(dc); return; }
        let old = SelectObject(dc, dib as HGDIOBJ);
        let src = pm.data();
        let n = (self.w * self.h * 4) as usize;
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, n);
        for i in (0..n).step_by(4) {
            dst[i] = src[i + 2];
            dst[i + 1] = src[i + 1];
            dst[i + 2] = src[i];
            dst[i + 3] = src[i + 3];
        }
        let pt_dst = POINT { x, y };
        let pt_src = POINT { x: 0, y: 0 };
        let size = SIZE { cx: self.w as i32, cy: self.h as i32 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8, BlendFlags: 0,
            SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let screen = GetDC(ptr::null_mut());
        UpdateLayeredWindow(self.hwnd, screen, &pt_dst, &size, dc, &pt_src, 0, &blend, ULW_ALPHA);
        ReleaseDC(ptr::null_mut(), screen);
        SelectObject(dc, old);
        DeleteObject(dib as HGDIOBJ);
        DeleteDC(dc);
    }

    fn show(&mut self, kind: PillKind, text: &str, level: f32) {
        if self.hwnd.is_null() {
            return;
        }
        let pm = self.render(kind, text, level);
        unsafe {
            if !self.visible {
                for a in [48u8, 120, 200, 255] {
                    self.paint(&pm, a);
                    if a < 255 {
                        std::thread::sleep(Duration::from_millis(8));
                    }
                }
                ShowWindow(self.hwnd, SW_SHOW);
                self.visible = true;
            } else {
                self.paint(&pm, 255);
            }
        }
        self.last = Some(pm);
    }

    fn hide(&mut self) {
        if !self.visible {
            return;
        }
        if let Some(pm) = self.last.take() {
            unsafe {
                for a in [176u8, 96, 32] {
                    self.paint(&pm, a);
                    std::thread::sleep(Duration::from_millis(8));
                }
                ShowWindow(self.hwnd, SW_HIDE);
            }
        } else {
            unsafe { ShowWindow(self.hwnd, SW_HIDE); }
        }
        self.visible = false;
    }
}

// ------------------------------------------------------------------ 本地润色（对齐 Python _polish_local）

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}
fn is_lat(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

/// 机械规整：去行首语气词、中英之间补空格、去叠词、压缩多余空格。
/// 与 Python 版 `_polish_local` 同规则，确定性、零耗时、不会改写内容。
pub fn polish_local(text: &str) -> String {
    let mut s: String = text.trim().to_string();
    // 压缩连续空格/制表符
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = false;
            out.push(ch);
        }
    }
    s = out;
    // 行首语气词 + 紧跟的标点/空格
    const FILLERS: [char; 6] = ['嗯', '啊', '呃', '哦', '欸', '额'];
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() && FILLERS.contains(&chars[i]) {
        i += 1;
    }
    if i > 0 {
        while i < chars.len() && matches!(chars[i], '，' | ',' | '、' | ' ' | '。' | '.') {
            i += 1;
        }
        s = chars[i..].iter().collect();
    }
    // 中英/数字之间补空格
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 8);
    for (idx, &ch) in chars.iter().enumerate() {
        if idx > 0 {
            let p = chars[idx - 1];
            if (is_cjk(p) && is_lat(ch)) || (is_lat(p) && is_cjk(ch)) {
                out.push(' ');
            }
        }
        out.push(ch);
    }
    s = out;
    // 去 2~3 字叠词："然后然后" -> "然后"
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < chars.len() {
        let mut collapsed = false;
        for n in [3usize, 2] {
            if i + 2 * n <= chars.len() {
                let a = &chars[i..i + n];
                let b = &chars[i + n..i + 2 * n];
                if a == b && a.iter().all(|&c| is_cjk(c)) {
                    out.extend(a.iter());
                    i += 2 * n;
                    collapsed = true;
                    break;
                }
            }
        }
        if !collapsed {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

// ------------------------------------------------------------------ LLM 润色（polish_mode=llm）

const POLISH_PROMPT: &str = "你是语音输入的整理助手。下面是一段语音识别得到的口语转写稿，请整理成可以直接使用的书面文字。\n\n\
要求：\n\
1. 只删纯语气词（嗯、啊、呃、那个）和完全重复的字词（\"然后然后\"）。像\"我发现\"\"我觉得\"\"我想说\"\"其实\"\"问题是\"这类表达说话人立场、态度和判断的词是内容，不是废话，必须原样保留。\n\
2. 把过长的句子按语义断成短句，补上正确的标点符号。\n\
3. 修正明显的口误、重复起句和被截断的半句。\n\
4. 中文与英文单词、数字之间加一个空格（例如\"5 个平台\"\"Agent 工具\"）。\n\
5. 严格保留原意、人称、主语和语气。不总结、不扩写、不改变信息量，也不要因为句子不够漂亮就删掉主谓结构。\n\
6. 整理后的字数不得少于原文的 70%。如果删完不足，说明删多了，回去把主语和动词补上。\n\
7. 口语里的数字按书面习惯写成阿拉伯数字（五个→5 个、三百块→300 块），但成语、俗语、专有名词里的数字保持原样（三心二意、一五一十）。\n\
8. 只输出整理后的正文，不要引号、不要代码块、不要任何解释说明。\n\n\
转写稿：\n";

fn http_post_json(host: &str, path: &str, bearer: &str, body: &str, timeout_s: u64) -> Result<String, String> {
    let tcp = std::net::TcpStream::connect((host, 443)).map_err(|e| format!("tcp: {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(timeout_s))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let connector = native_tls::TlsConnector::new().map_err(|e| format!("tls init: {e}"))?;
    let mut tls = connector.connect(host, tcp).map_err(|e| format!("tls: {e}"))?;
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path, host, bearer, body.len(), body
    );
    tls.write_all(req.as_bytes()).map_err(|e| format!("write: {e}"))?;
    let mut resp = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => resp.extend_from_slice(&buf[..n]),
            Err(e) => {
                if resp.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                return Err(format!("read: {e}"));
            }
        }
    }
    let text = String::from_utf8_lossy(&resp).to_string();
    let idx = text.find("\r\n\r\n").ok_or_else(|| format!("bad response: {}", text.chars().take(120).collect::<String>()))?;
    let head = &text[..idx];
    let body_raw = &text[idx + 4..];
    let status = head.lines().next().unwrap_or("");
    let mut body_text = body_raw.to_string();
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let mut out: Vec<u8> = Vec::new();
        let mut rest = body_raw.as_bytes();
        loop {
            let nl = match rest.windows(2).position(|w| w == b"\r\n") { Some(i) => i, None => break };
            let sz_s = String::from_utf8_lossy(&rest[..nl]);
            let sz = usize::from_str_radix(sz_s.split(';').next().unwrap_or("0").trim(), 16).unwrap_or(0);
            if sz == 0 || rest.len() < nl + 2 + sz {
                break;
            }
            out.extend_from_slice(&rest[nl + 2..nl + 2 + sz]);
            let next = nl + 2 + sz + 2;
            if next >= rest.len() { break; }
            rest = &rest[next..];
        }
        body_text = String::from_utf8_lossy(&out).to_string();
    }
    if !status.contains(" 200") {
        return Err(format!("http {}: {}", status, body_text.chars().take(200).collect::<String>()));
    }
    Ok(body_text)
}

pub fn llm_polish(text: &str, cfg: &Config) -> Result<String, String> {
    let prompt = format!("{}{}", POLISH_PROMPT, text);
    let model = if cfg.polish_model.is_empty() { "deepseek-v4.1-flash" } else { cfg.polish_model.as_str() };
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": cfg.polish_temperature,
    }).to_string();
    let out = http_post_json("dashscope.aliyuncs.com", "/compatible-mode/v1/chat/completions", &cfg.api_key, &body, 12)?;
    let v: serde_json::Value = serde_json::from_str(&out).map_err(|e| format!("json: {e}"))?;
    let c = v
        .get("choices").and_then(|x| x.get(0))
        .and_then(|x| x.get("message"))
        .and_then(|x| x.get("content")).and_then(|x| x.as_str())
        .unwrap_or("").trim().to_string();
    if c.is_empty() { Ok(text.to_string()) } else { Ok(c) }
}

fn polish_worth(text: &str, cfg: &Config) -> bool {
    if text.is_empty() {
        return false;
    }
    if cfg.polish_skip_chars > 0 && text.chars().count() < cfg.polish_skip_chars {
        const TIC: [&str; 8] = ["嗯", "啊", "呃", "唉", "那个", "就是说", "然后", "那么"];
        return TIC.iter().any(|w| text.contains(w));
    }
    true
}

pub fn apply_polish(text: &str, cfg: &Config) -> String {
    if text.is_empty() || !cfg.polish {
        return text.to_string();
    }
    let mode = cfg.polish_mode.to_ascii_lowercase();
    if mode == "off" {
        return text.to_string();
    }
    if mode == "local" {
        let out = polish_local(text);
        if out != text {
            log_line(&format!("[polish] local ({} chars)", text.chars().count()));
        }
        return out;
    }
    if !polish_worth(text, cfg) {
        log_line(&format!("[polish] skipped ({} chars, short and clean)", text.chars().count()));
        return text.to_string();
    }
    let t0 = Instant::now();
    match llm_polish(text, cfg) {
        Ok(out) => {
            log_line(&format!(
                "[polish] {:.1}s ({} chars) {}",
                t0.elapsed().as_secs_f32(),
                text.chars().count(),
                if out == text { "unchanged" } else { "changed" }
            ));
            out
        }
        Err(e) => {
            log_line(&format!("[warn] polish skipped: {e}"));
            text.to_string()
        }
    }
}

pub fn polish_for_test(cfg: &Config, text: &str) -> String {
    apply_polish(text, cfg)
}

// ------------------------------------------------------------------ 录音存档 takes/

fn save_take_wav(pcm: &[i16], cfg: &Config) {
    if !cfg.save_audio || pcm.is_empty() {
        return;
    }
    let local = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let dir = std::path::PathBuf::from(local).join("qwen-voice").join("takes");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let path = dir.join(format!("{}.wav", stamp));
    let rate = cfg.sample_rate.max(8000);
    let data_bytes = (pcm.len() * 2) as u32;
    let mut out: Vec<u8> = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for v in pcm {
        out.extend_from_slice(&v.to_le_bytes());
    }
    if let Err(e) = fs::write(&path, &out) {
        log_line(&format!("[warn] save take failed: {e}"));
        return;
    }
    if let Ok(rd) = fs::read_dir(&dir) {
        let mut files: Vec<std::path::PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|x| x == "wav").unwrap_or(false))
            .collect();
        files.sort();
        let keep = cfg.keep_takes.max(1);
        if files.len() > keep {
            for p in &files[..files.len() - keep] {
                let _ = fs::remove_file(p);
            }
        }
    }
}

// ------------------------------------------------------------------ 剪贴板 / 粘贴

fn clip_set(text: &str) -> bool {
    let data: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = data.len() * 2;
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if h.is_null() { return false; }
        let p = GlobalLock(h);
        if p.is_null() { return false; }
        ptr::copy_nonoverlapping(data.as_ptr() as *const u8, p as *mut u8, bytes);
        GlobalUnlock(h);
        if OpenClipboard(ptr::null_mut()) == 0 { return false; }
        EmptyClipboard();
        let r = SetClipboardData(13, h);
        CloseClipboard();
        !r.is_null()
    }
}

fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), 256) };
    if n <= 0 { return String::new(); }
    OsString::from_wide(&buf[..n as usize]).to_string_lossy().to_string()
}

fn focus_target(hwnd: HWND) -> bool {
    unsafe {
        if IsWindow(hwnd) == 0 { return false; }
        if GetForegroundWindow() == hwnd { return true; }
        let fg = GetForegroundWindow();
        let tid_fg = {
            let mut pid = 0u32;
            windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(fg, &mut pid)
        };
        let tid_me = GetCurrentThreadId();
        let attached = tid_fg != 0 && tid_fg != tid_me && AttachThreadInput(tid_me, tid_fg, 1) != 0;
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if attached { AttachThreadInput(tid_me, tid_fg, 0); }
        std::thread::sleep(Duration::from_millis(30));
        GetForegroundWindow() == hwnd
    }
}

/// 找 pythonw.exe：优先环境变量 VOICE_PYTHONW，其次常见按用户安装路径，最后 PATH 上的 pythonw。
fn find_pythonw(local: &str) -> Option<std::path::PathBuf> {
    if let Ok(v) = std::env::var("VOICE_PYTHONW") {
        let p = std::path::PathBuf::from(v);
        if p.exists() {
            return Some(p);
        }
    }
    for ver in ["Python313", "Python312", "Python311", "Python310"] {
        let p = std::path::PathBuf::from(local).join("Programs").join("Python").join(ver).join("pythonw.exe");
        if p.exists() {
            return Some(p);
        }
    }
    Some(std::path::PathBuf::from("pythonw.exe"))
}

/// Ctrl+V 粘贴；Chromium/Electron 窗口先借 remote_mapper 的 UIA 助手把 DOM 焦点送回输入框。
fn paste_text(text: &str, target: HWND, log: &mut dyn FnMut(&str)) -> (String, String) {
    if !clip_set(text) {
        log("[warn] clipboard set failed");
    }
    if target.is_null() || unsafe { IsWindow(target) } == 0 {
        return ("clip".into(), "原文框已关".into());
    }
    if !focus_target(target) {
        return ("clip".into(), "光标未就绪".into());
    }
    let cls = window_class(target);
    if cls.contains("Chrome_WidgetWin") {
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        // 可选增强：Chromium/Electron 窗口里粘贴前用外部 UIA 助手把 DOM 焦点送回输入框。
        // 没有该脚本也能正常粘贴（只是焦点被抢走时可能贴不进去）。
        let script = std::env::var("VOICE_UIA_HELPER").ok().filter(|x| !x.is_empty()).map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(&local).join("qwen-voice").join("遥控器映射").join("remote_mapper.py"));
        if script.exists() {
            if let Some(pyw) = find_pythonw(&local) {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new(pyw)
                    .arg(&script).arg("--focus").arg("active_input")
                    .creation_flags(0x0800_0000)
                    .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
                    .spawn();
                std::thread::sleep(Duration::from_millis(260));
            }
        }
    }
    std::thread::sleep(Duration::from_millis(100));
    unsafe {
        keybd_event(0x11, 0, 0, 0);
        std::thread::sleep(Duration::from_millis(12));
        keybd_event(0x56, 0, 0, 0);
        std::thread::sleep(Duration::from_millis(12));
        keybd_event(0x56, 0, 2, 0);
        keybd_event(0x11, 0, 2, 0);
    }
    ("ok".into(), "已粘贴".into())
}

// ------------------------------------------------------------------ ASR 事件

enum AsrEv {
    Partial(String),
    Final(String),
    Err(String),
}

fn asr_json_event(t: &str, tx: &Sender<AsrEv>) {
    let v: serde_json::Value = match serde_json::from_str(t) { Ok(v) => v, Err(_) => return };
    let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match typ {
        "error" => {
            let e = v.get("error").cloned().unwrap_or(serde_json::Value::Null);
            let code = e.get("code").and_then(|x| x.as_str()).or_else(|| e.get("type").and_then(|x| x.as_str())).unwrap_or("");
            let msg = e.get("message").and_then(|x| x.as_str()).unwrap_or("");
            let _ = tx.send(AsrEv::Err(format!("{} {}", code, msg)));
        }
        "conversation.item.input_audio_transcription.delta" | "conversation.item.input_audio_transcription.text" => {
            let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("");
            let stash = v.get("stash").and_then(|x| x.as_str()).unwrap_or("");
            let mut txt = format!("{}{}", text, stash).trim().to_string();
            if txt.is_empty() {
                txt = v.get("transcript").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            }
            if !txt.is_empty() { let _ = tx.send(AsrEv::Partial(txt)); }
        }
        "conversation.item.input_audio_transcription.completed" => {
            let txt = v.get("transcript").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let _ = tx.send(AsrEv::Final(txt));
        }
        _ => {}
    }
}

struct AsrSession {
    cmd: Sender<String>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl AsrSession {
    fn start(cfg: &Config, tx: Sender<AsrEv>) -> Result<AsrSession, String> {
        let url = "wss://dashscope.aliyuncs.com";
        let path = format!("/api-ws/v1/realtime?model={}", cfg.asr_model);
        let headers = vec![
            ("Authorization", format!("bearer {}", cfg.api_key)),
            ("OpenAI-Beta", "realtime=v1".to_string()),
        ];
        let mut c = WsClient::connect(url, &path, &headers)?;
        fn wait_type(c: &mut WsClient, want: &str, ms: u64) -> Result<(), String> {
            let end = Instant::now() + Duration::from_millis(ms);
            loop {
                if Instant::now() >= end {
                    return Err(format!("no {} within {}ms", want, ms));
                }
                let msgs = c.recv_some(30)?;
                for t in msgs {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::Value::Null);
                    let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                    if typ == want {
                        return Ok(());
                    }
                    if typ == "error" {
                        return Err(format!("asr error: {}", t.chars().take(160).collect::<String>()));
                    }
                }
            }
        }
        wait_type(&mut c, "session.created", 6000)?;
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
        c.send_text(&upd.to_string())?;
        wait_type(&mut c, "session.updated", 6000)?;

        // 单一 WS 拥有者线程：发送走命令队列，接收在 recv_some 里短超时轮询；
        // 不再有跨线程锁竞争，半包也留在 WsClient 内部缓冲里，不会丢字节。
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let stop = Arc::new(AtomicBool::new(false));
        let st2 = stop.clone();
        let join = std::thread::spawn(move || {
            let mut c = c;
            loop {
                loop {
                    match cmd_rx.try_recv() {
                        Ok(m) => {
                            if let Err(e) = c.send_text(&m) {
                                if !st2.load(Ordering::Relaxed) {
                                    let _ = tx.send(AsrEv::Err(e));
                                }
                                return;
                            }
                            if m.contains("session.finish") {
                                std::thread::sleep(Duration::from_millis(120));
                                return;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if st2.load(Ordering::Relaxed) {
                    return;
                }
                match c.recv_some(12) {
                    Ok(msgs) => {
                        for t in msgs {
                            asr_json_event(&t, &tx);
                        }
                    }
                    Err(e) => {
                        if !st2.load(Ordering::Relaxed) {
                            let _ = tx.send(AsrEv::Err(e));
                        }
                        return;
                    }
                }
            }
        });
        Ok(AsrSession { cmd: cmd_tx, stop, join: Some(join) })
    }

    fn send_audio(&self, pcm: &[i16]) {
        let bytes: Vec<u8> = pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let msg = serde_json::json!({"type": "input_audio_buffer.append", "audio": b64}).to_string();
        let _ = self.cmd.send(msg);
    }

    fn try_send_audio(&self, pcm: &[i16]) -> bool {
        self.send_audio(pcm);
        true
    }

    fn send_cmd(&self, msg: &str) {
        let _ = self.cmd.send(msg.to_string());
    }

    fn close(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.cmd.send("{\"type\":\"session.finish\"}".to_string());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

// ------------------------------------------------------------------ 音频采集

pub struct Recorder {
    _cap: Capture,
    rx: mpsc::Receiver<Vec<i16>>,
    dec: Decimator,
}

impl Recorder {
    pub fn start(device: u32) -> Result<Recorder, String> {
        let (tx, rx) = mpsc::channel::<Vec<i16>>();
        let cap = audio::start(device, 48000, 4800, move |blk| { let _ = tx.send(blk.to_vec()); })?;
        Ok(Recorder { _cap: cap, rx, dec: Decimator::new(3, 63) })
    }
    /// 取出当前所有新块，降采样到 16k 并转成 i16（带自动增益目标峰值 0.5）。
    pub fn pull(&mut self, out: &mut Vec<i16>) -> usize {
        let mut blocks = 0;
        while let Ok(blk) = self.rx.try_recv() {
            blocks += 1;
            let f: Vec<f32> = blk.iter().map(|&v| v as f32 / 32768.0).collect();
            let y = self.dec.push(&f);
            for v in y {
                let s = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
                out.push(s);
            }
        }
        blocks
    }
}

/// 解析 config input_device → waveIn 设备号（PortAudio MME 索引 = waveIn + 1）。
pub fn wavein_device(cfg: &Config) -> u32 {
    match cfg.input_device {
        Some(0) | None => u32::MAX,
        Some(i) => i - 1,
    }
}

/// 峰值幅度 → 原版电平映射：-48 dBFS 起跳，-18 dBFS 满格，低于 -49 归零。
fn level_from_peak(peak: f32) -> f32 {
    if peak <= 1.0e-5 {
        return 0.0;
    }
    let db = 20.0 * peak.log10();
    if db < -49.0 {
        0.0
    } else {
        ((db + 48.0) / 30.0).clamp(0.0, 1.0)
    }
}

fn key_down() -> bool {
    unsafe {
        let alt = GetAsyncKeyState(0xA5) as u16 & 0x8000 != 0;
        let f5 = GetAsyncKeyState(0x74) as u16 & 0x8000 != 0;
        alt || f5
    }
}

struct Shared {
    recording: AtomicBool,
    busy: AtomicBool,
}

fn heartbeat(shared: Arc<Shared>) {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let p = std::path::PathBuf::from(local).join("qwen-voice").join("heartbeat.json");
    loop {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let rec = shared.recording.load(Ordering::Relaxed);
        let busy = shared.busy.load(Ordering::Relaxed);
        let body = format!(
            "{{\"ts\": {:.1}, \"pid\": {}, \"listener\": true, \"raw\": true, \"remote\": true, \"hold\": true, \"restarts\": 0, \"recording\": {}, \"busy\": {}}}",
            ts, std::process::id(), rec, busy);
        let tmp = p.with_extension("json.tmp");
        if fs::write(&tmp, body).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
        std::thread::sleep(Duration::from_millis(1800));
    }
}

fn append_history(raw: &str, final_text: &str, secs: f64, delivered: &str) {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let dir = std::path::PathBuf::from(local).join("qwen-voice").join("语音输入");
    let _ = fs::create_dir_all(&dir);
    let rec = serde_json::json!({
        "ts": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "seconds": (secs * 10.0).round() / 10.0,
        "raw": raw,
        "polished": final_text,
        "delivered": delivered,
    });
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(dir.join("_history.jsonl")) {
        let _ = writeln!(f, "{}", rec);
    }
}

pub fn run(cfg: Config) -> i32 {
    // 单实例
    unsafe {
        SetProcessDPIAware();
        let name = wide("Local\\QwenVoiceRust");
        let h = CreateMutexW(ptr::null(), 0, name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            log_line("[warn] another voice_input is running; exit");
            return 0;
        }
        if h.is_null() {
            log_line("[warn] create mutex failed");
        }
    }
    install_esc_hook();

    let mut pill = Pill::new();
    if !cfg.api_key_ok() {
        let p = crate::config::config_path();
        log_line(&format!(
            "[warn] 尚未配置 DashScope API Key。请打开 {} 填写 api_key（或设置环境变量 DASHSCOPE_API_KEY）后重新启动。",
            p.display()
        ));
        pill.show(PillKind::Err, "未配置 API Key：请编辑 config.json", 0.0);
        std::thread::sleep(Duration::from_secs(6));
        pill.hide();
        return 1;
    }
    let shared = Arc::new(Shared { recording: AtomicBool::new(false), busy: AtomicBool::new(false) });
    {
        let sh = shared.clone();
        std::thread::spawn(move || heartbeat(sh));
    }
    log_line(&format!("[ready] voice_input rust started (pid {}, model {})", std::process::id(), cfg.asr_model));
    let dev = wavein_device(&cfg);

    loop {
        if !key_down() {
            std::thread::sleep(Duration::from_millis(8));
            continue;
        }
        PILL_CLICK.store(0, Ordering::Relaxed);
        // 按下：开始一次 take
        unsafe {
            shared.recording.store(true, Ordering::Relaxed);
            shared.busy.store(true, Ordering::Relaxed);
        }
        REC_ACTIVE.store(true, Ordering::Relaxed);
        let target = unsafe { GetForegroundWindow() };
        let t0 = Instant::now();
        pill.show(PillKind::Rec, "聆听中…", 0.0);

        // 采集先开（开头 0.4~0.8s 的块先排队，连接完成后补发）
        let mut rec = match Recorder::start(dev) {
            Ok(r) => r,
            Err(e) => {
                log_line(&format!("[error] capture open failed: {e}"));
                pill.show(PillKind::Err, "麦克风打开失败", 0.0);
                std::thread::sleep(Duration::from_millis(1500));
                pill.hide();
                unsafe {
                    shared.recording.store(false, Ordering::Relaxed);
                    shared.busy.store(false, Ordering::Relaxed);
                }
                REC_ACTIVE.store(false, Ordering::Relaxed);
                while key_down() { pump_messages(); std::thread::sleep(Duration::from_millis(15)); }
                continue;
            }
        };
        let (tx, rx) = mpsc::channel::<AsrEv>();
        let sess = match AsrSession::start(&cfg, tx.clone()) {
            Ok(s) => s,
            Err(e) => {
                log_line(&format!("[error] asr start failed: {e}"));
                drop(rec);
                pill.show(PillKind::Err, "识别连接失败", 0.0);
                std::thread::sleep(Duration::from_millis(1500));
                pill.hide();
                unsafe {
                    shared.recording.store(false, Ordering::Relaxed);
                    shared.busy.store(false, Ordering::Relaxed);
                }
                REC_ACTIVE.store(false, Ordering::Relaxed);
                while key_down() { pump_messages(); std::thread::sleep(Duration::from_millis(15)); }
                continue;
            }
        };
        log_line(&format!("[start] target={} asr ready in {}ms", target as isize, t0.elapsed().as_millis()));

        let mut pcm_buf: Vec<i16> = Vec::with_capacity(1600);
        let mut take_pcm: Vec<i16> = Vec::new();
        let mut partial = String::new();
        let mut final_text = String::new();
        let mut last_level_ui = Instant::now();
        let mut sent_samples: u64 = 0;
        let mut cancelled = false;

        // 录音直到松手 / 点右侧勾 / 点左侧 X / 按 Esc
        let mut released_at: Option<Instant> = None;
        loop {
            pump_messages();
            let click = PILL_CLICK.load(Ordering::Relaxed);
            if click == 1 {
                cancelled = true;
                break;
            }
            if click == 2 {
                break;
            }
            rec.pull(&mut pcm_buf);
            if pcm_buf.len() >= 800 { // 50ms 一批发
                let peak = pcm_buf.iter().fold(0f32, |a, &v| a.max((v as f32).abs() / 32768.0));
                let gain = if peak > 0.0001 { (0.5 / peak).clamp(1.0, 8.0) } else { 1.0 };
                let out: Vec<i16> = pcm_buf.iter().map(|&v| ((v as f32 * gain).clamp(-32768.0, 32767.0)) as i16).collect();
                if sess.try_send_audio(&out) {
                    sent_samples += out.len() as u64;
                    take_pcm.extend_from_slice(&out);
                    pcm_buf.clear();
                } else if pcm_buf.len() > 16000 * 4 {
                    pcm_buf.drain(..pcm_buf.len() - 16000 * 2); // 防止无界堆积
                }
                while let Ok(ev) = rx.try_recv() {
                    match ev {
                        AsrEv::Partial(t) => { partial = t; }
                        AsrEv::Final(t) => { if !t.is_empty() { final_text = t; } }
                        AsrEv::Err(e) => { log_line(&format!("[warn] asr error: {e}")); }
                    }
                    let lvl = level_from_peak(peak);
                    pill.show(PillKind::Rec, if partial.is_empty() { "聆听中…" } else { partial.as_str() }, lvl);
                    last_level_ui = Instant::now();
                }
            }
            let down = key_down();
            if !down && released_at.is_none() {
                released_at = Some(Instant::now());
            }
            if let Some(ra) = released_at {
                if ra.elapsed() >= Duration::from_millis(350) { break; }
            }
            if t0.elapsed().as_secs() >= cfg.max_seconds as u64 { break; }
            if last_level_ui.elapsed() >= Duration::from_millis(90) {
                let peak = pcm_buf.iter().fold(0f32, |a, &v| a.max((v as f32).abs() / 32768.0));
                pill.show(PillKind::Rec, if partial.is_empty() { "聆听中…" } else { partial.as_str() }, level_from_peak(peak));
                last_level_ui = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        REC_ACTIVE.store(false, Ordering::Relaxed);
        // 收尾：清空剩余块（同样做自动增益）+ commit + 等 completed
        rec.pull(&mut pcm_buf);
        if !pcm_buf.is_empty() {
            let peak = pcm_buf.iter().fold(0f32, |a, &v| a.max((v as f32).abs() / 32768.0));
            let gain = if peak > 0.0001 { (0.5 / peak).clamp(1.0, 8.0) } else { 1.0 };
            let out: Vec<i16> = pcm_buf.iter().map(|&v| ((v as f32 * gain).clamp(-32768.0, 32767.0)) as i16).collect();
            if !cancelled {
                sess.send_audio(&out);
            }
            sent_samples += out.len() as u64;
            take_pcm.extend_from_slice(&out);
        }
        drop(rec);

        if cancelled {
            sess.close();
            log_line(&format!("[cancel] take discarded after {:.1}s", t0.elapsed().as_secs_f64()));
            pill.show(PillKind::Err, "已取消", 0.0);
            std::thread::sleep(Duration::from_millis(420));
            pill.hide();
            PILL_CLICK.store(0, Ordering::Relaxed);
            unsafe {
                shared.recording.store(false, Ordering::Relaxed);
                shared.busy.store(false, Ordering::Relaxed);
            }
            while key_down() { pump_messages(); std::thread::sleep(Duration::from_millis(15)); }
            continue;
        }

        save_take_wav(&take_pcm, &cfg);
        log_line(&format!("[audio] sent {} samples ({:.1}s)", sent_samples, sent_samples as f64 / 16000.0));
        pill.show(PillKind::Work, if partial.is_empty() { "识别中…" } else { partial.as_str() }, 0.0);
        sess.send_cmd("{\"type\":\"input_audio_buffer.commit\"}");
        let wait_until = Instant::now() + Duration::from_millis(5000);
        while Instant::now() < wait_until {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(AsrEv::Final(t)) => { if !t.is_empty() { final_text = t; } break; }
                Ok(AsrEv::Partial(t)) => { partial = t; }
                Ok(AsrEv::Err(e)) => { log_line(&format!("[warn] asr error: {e}")); }
                Err(_) => {}
            }
            if !final_text.is_empty() { break; }
        }
        sess.close();
        let text = if !final_text.is_empty() { final_text.clone() } else { partial.clone() };
        let text = text.trim().to_string();
        let text = apply_polish(&text, &cfg);
        let secs = t0.elapsed().as_secs_f64();
        if text.is_empty() {
            log_line("[out] (empty)");
            pill.show(PillKind::Err, "没听清，再说一遍", 0.0);
            std::thread::sleep(Duration::from_millis(1400));
            pill.hide();
        } else {
            log_line(&format!("[out] {}", text));
            let mut logf = |m: &str| log_line(m);
            let (state, caption) = paste_text(&text, target, &mut logf);
            log_line(&format!("[deliver] {} {} ({:.1}s)", state, caption, secs));
            append_history(&text, &text, secs, &state);
            pill.show(PillKind::Ok, &format!("{} {}", caption, text.chars().take(24).collect::<String>()), 0.0);
            std::thread::sleep(Duration::from_millis(650));
            pill.hide();
        }
        unsafe {
            shared.recording.store(false, Ordering::Relaxed);
            shared.busy.store(false, Ordering::Relaxed);
        }
        // 等按键松开，避免按住不放触发下一次
        while key_down() { pump_messages(); std::thread::sleep(Duration::from_millis(15)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polish_strips_leading_filler_and_spacing() {
        assert_eq!(polish_local("嗯，今天  OK 的"), "今天 OK 的");
        assert_eq!(polish_local("然后然后我们走"), "然后我们走");
        assert_eq!(polish_local("用Rust写"), "用 Rust 写");
        assert_eq!(polish_local(""), "");
    }
}
