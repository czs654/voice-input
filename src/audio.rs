//! MME 录音（winmm waveIn）+ 63-tap FIR 降采样（对齐 Python Decimator）+ 电平统计。
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Media::Audio::{
    waveInAddBuffer, waveInClose, waveInGetDevCapsW, waveInGetNumDevs, waveInOpen,
    waveInPrepareHeader, waveInReset, waveInStart, waveInStop, waveInUnprepareHeader,
    WAVEHDR, WAVEINCAPSW, WAVEFORMATEX, HWAVEIN,
};

pub struct Decimator {
    k: usize,
    taps: usize,
    h: Vec<f32>,
    tail: Vec<f32>,
    phase: usize,
}

impl Decimator {
    pub fn new(k: usize, taps: usize) -> Decimator {
        let k = k.max(1);
        let cutoff = 0.45 / k as f64;
        let mut h = Vec::with_capacity(taps);
        let mid = (taps - 1) as f64 / 2.0;
        for i in 0..taps {
            let n = i as f64 - mid;
            let sinc = if n.abs() < 1e-12 { 1.0 } else {
                let x = 2.0 * std::f64::consts::PI * cutoff * n;
                x.sin() / x
            };
            let w = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * (i as f64) / ((taps - 1) as f64)).cos();
            h.push((sinc * w) as f32);
        }
        let sum: f32 = h.iter().sum();
        for v in h.iter_mut() { *v /= sum; }
        Decimator { k, taps, h, tail: vec![0.0; taps - 1], phase: 0 }
    }

    pub fn push(&mut self, x: &[f32]) -> Vec<f32> {
        if self.k <= 1 || x.is_empty() {
            return x.to_vec();
        }
        let mut buf = Vec::with_capacity(self.tail.len() + x.len());
        buf.extend_from_slice(&self.tail);
        buf.extend_from_slice(x);
        self.tail = buf[buf.len() - (self.taps - 1)..].to_vec();
        let out_len = buf.len().saturating_sub(self.taps - 1);
        let mut y = Vec::with_capacity(out_len);
        for i in 0..out_len {
            let mut acc = 0f32;
            for j in 0..self.taps {
                acc += buf[i + j] * self.h[j];
            }
            y.push(acc);
        }
        if y.is_empty() { return y; }
        let start = (self.k - self.phase) % self.k;
        let out: Vec<f32> = y[start..].iter().step_by(self.k).copied().collect();
        self.phase = (self.phase + y.len()) % self.k;
        out
    }
}

pub fn list_devices() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let n = unsafe { waveInGetNumDevs() };
    for i in 0..n {
        let mut caps: WAVEINCAPSW = unsafe { std::mem::zeroed() };
        let r = unsafe { waveInGetDevCapsW(i as usize, &mut caps, std::mem::size_of::<WAVEINCAPSW>() as u32) };
        if r != 0 { continue; }
        let pname: [u16; 32] = unsafe { ptr::read_unaligned(ptr::addr_of!(caps.szPname)) };
        let len = pname.iter().position(|&c| c == 0).unwrap_or(pname.len());
        let name = String::from_utf16_lossy(&pname[..len]);
        out.push((i, name));
    }
    out
}

pub struct Capture {
    hwi: HWAVEIN,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

unsafe impl Send for Capture {}

const N_BUFS: usize = 4;

struct BufSlot {
    data: Box<[i16]>,
    hdr: Box<WAVEHDR>,
    queued: bool,
}

struct SendHwi(HWAVEIN);
unsafe impl Send for SendHwi {}
struct SendSlots(Vec<BufSlot>);
unsafe impl Send for SendSlots {}

/// 启动录音：按 block_samples（48k 时 4800=100ms）分块，回调收到 i16 块。
pub fn start(
    device: u32,
    rate: u32,
    block_samples: usize,
    mut on_block: impl FnMut(&[i16]) + Send + 'static,
) -> Result<Capture, String> {
    let fmt = WAVEFORMATEX {
        wFormatTag: 1u16,
        nChannels: 1,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let mut hwi: HWAVEIN = ptr::null_mut();
    let r = unsafe { waveInOpen(&mut hwi, device, &fmt, 0, 0, 0) };
    if r != 0 {
        return Err(format!("waveInOpen 失败 code={}", r));
    }
    let mut slots: Vec<BufSlot> = Vec::with_capacity(N_BUFS);
    for _ in 0..N_BUFS {
        let mut data = vec![0i16; block_samples].into_boxed_slice();
        let mut hdr: Box<WAVEHDR> = Box::new(unsafe { std::mem::zeroed() });
        hdr.lpData = data.as_mut_ptr() as *mut u8;
        hdr.dwBufferLength = (block_samples * 2) as u32;
        let r = unsafe { waveInPrepareHeader(hwi, &mut *hdr, std::mem::size_of::<WAVEHDR>() as u32) };
        if r != 0 {
            unsafe { waveInClose(hwi) };
            return Err(format!("waveInPrepareHeader 失败 code={}", r));
        }
        let r = unsafe { waveInAddBuffer(hwi, &mut *hdr, std::mem::size_of::<WAVEHDR>() as u32) };
        if r != 0 {
            unsafe { waveInClose(hwi) };
            return Err(format!("waveInAddBuffer 失败 code={}", r));
        }
        slots.push(BufSlot { data, hdr, queued: true });
    }
    let r = unsafe { waveInStart(hwi) };
    if r != 0 {
        unsafe { waveInClose(hwi) };
        return Err(format!("waveInStart 失败 code={}", r));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let st = stop.clone();
    let hwi_w = SendHwi(hwi);
    let slots_w = SendSlots(slots);
    let join = thread::spawn(move || {
        let hwi_w = hwi_w;
        let slots_w = slots_w;
        let hwi = hwi_w.0;
        let mut slots = slots_w.0;
        while !st.load(Ordering::Relaxed) {
            for s in slots.iter_mut() {
                let flags = unsafe { ptr::read_unaligned(ptr::addr_of!((*s.hdr).dwFlags)) };
                if s.queued && (flags & 1) != 0 {
                    // WHDR_DONE
                    let n = unsafe { ptr::read_unaligned(ptr::addr_of!((*s.hdr).dwBytesRecorded)) } as usize / 2;
                    let n = n.min(s.data.len());
                    on_block(&s.data[..n]);
                    s.queued = false;
                    unsafe {
                        // 重新加回队列前清 done 位（waveInAddBuffer 会重置）
                        let cur = ptr::read_unaligned(ptr::addr_of!((*s.hdr).dwFlags));
                        ptr::write_unaligned(ptr::addr_of_mut!((*s.hdr).dwFlags), cur & !1);
                        let _ = waveInAddBuffer(hwi, &mut *s.hdr, std::mem::size_of::<WAVEHDR>() as u32);
                    }
                    s.queued = true;
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        unsafe {
            waveInStop(hwi);
            waveInReset(hwi);
            for s in slots.iter_mut() {
                let _ = waveInUnprepareHeader(hwi, &mut *s.hdr, std::mem::size_of::<WAVEHDR>() as u32);
            }
        }
    });
    Ok(Capture { hwi, stop, thread: Some(join) })
}

impl Capture {
    pub fn hwi(&self) -> HWAVEIN { self.hwi }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.thread.take() {
            let _ = j.join();
        }
        unsafe {
            waveInClose(self.hwi);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimator_preserves_dc_and_length() {
        let mut d = Decimator::new(3, 63);
        let x = vec![0.25f32; 4800];
        let y = d.push(&x);
        assert!((y.len() as i32 - 1600).abs() <= 1);
        let mid = y[y.len() / 2];
        assert!((mid - 0.25).abs() < 1e-3, "DC gain unity, got {mid}");
    }
}
