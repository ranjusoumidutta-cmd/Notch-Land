//! A light "tap" when something opens: a very short, soft click from the speakers (most PCs have no haptic motor,
//! so the speakers stand in for one). It plays on an audio stream of its own, so it mixes with the other sounds
//! (the Siri sounds included) instead of cutting them off. One small worker keeps the stream open for a few
//! seconds after a tap, so a quick run of taps starts at once; after that nothing is held.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static ON: AtomicBool = AtomicBool::new(true);
static TX: Mutex<Option<Sender<()>>> = Mutex::new(None);

const RATE: u32 = 44_100;
/// How long the stream stays open after the last tap.
const IDLE: Duration = Duration::from_secs(4);

/// Settings: taps on or off.
pub fn set_enabled(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Tap (does nothing when taps are off; taps closer together than 45 ms count as one).
pub fn tick() {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    if let Ok(mut last) = LAST.lock() {
        if last.is_some_and(|t| t.elapsed() < Duration::from_millis(45)) {
            return;
        }
        *last = Some(Instant::now());
    }
    let Ok(mut g) = TX.lock() else { return };
    if let Some(tx) = g.as_ref() {
        if tx.send(()).is_ok() {
            return;
        }
    }
    // no worker yet (or it has ended): start one and hand it this tap
    let (tx, rx) = channel::<()>();
    let started = std::thread::Builder::new().name("haptic".into()).spawn(move || unsafe { worker(rx) }).is_ok();
    if started && tx.send(()).is_ok() {
        *g = Some(tx);
    } else {
        *g = None;
    }
}

/// The tap itself: 16-bit mono samples, made once. A soft, low thump with a tiny click on top, about 28 ms, with
/// a gentle start and end so the speaker never pops.
fn samples() -> &'static [i16] {
    static PCM: std::sync::OnceLock<Vec<i16>> = std::sync::OnceLock::new();
    PCM.get_or_init(|| {
        let n = (RATE as f32 * 0.028) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let tau = std::f32::consts::TAU;
                let attack = (t / 0.0012).min(1.0);
                let release = ((n - i) as f32 / (RATE as f32 * 0.004)).min(1.0);
                let thump = (tau * 165.0 * t).sin() * (-t / 0.0075).exp();
                let click = (tau * 2300.0 * t).sin() * (-t / 0.0011).exp() * 0.30;
                let v = (thump + click) * attack * release * 0.30;
                (v.clamp(-1.0, 1.0) * 32767.0) as i16
            })
            .collect()
    })
}

#[repr(C)]
struct WaveFormat {
    tag: u16,
    channels: u16,
    rate: u32,
    bytes_per_sec: u32,
    align: u16,
    bits: u16,
    extra: u16,
}

#[repr(C)]
struct WaveHdr {
    data: *mut u8,
    len: u32,
    recorded: u32,
    user: usize,
    flags: u32,
    loops: u32,
    next: *mut WaveHdr,
    reserved: usize,
}

const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
const WHDR_DONE: u32 = 0x1;

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveOutOpen(out: *mut isize, device: u32, fmt: *const WaveFormat, cb: usize, inst: usize, flags: u32) -> u32;
    fn waveOutPrepareHeader(h: isize, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutUnprepareHeader(h: isize, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutWrite(h: isize, hdr: *mut WaveHdr, size: u32) -> u32;
    fn waveOutReset(h: isize) -> u32;
    fn waveOutClose(h: isize) -> u32;
}

unsafe fn open_out() -> Option<isize> {
    let fmt = WaveFormat { tag: 1, channels: 1, rate: RATE, bytes_per_sec: RATE * 2, align: 2, bits: 16, extra: 0 };
    let mut h: isize = 0;
    let r = unsafe { waveOutOpen(&mut h, WAVE_MAPPER, &fmt, 0, 0, 0) };
    (r == 0 && h != 0).then_some(h)
}

/// Play the tap on an open stream and wait until it is done. False when the stream no longer works.
unsafe fn play(h: isize) -> bool {
    let pcm = samples();
    let mut hdr = WaveHdr {
        data: pcm.as_ptr() as *mut u8,
        len: (pcm.len() * 2) as u32,
        recorded: 0,
        user: 0,
        flags: 0,
        loops: 0,
        next: std::ptr::null_mut(),
        reserved: 0,
    };
    let size = std::mem::size_of::<WaveHdr>() as u32;
    unsafe {
        if waveOutPrepareHeader(h, &mut hdr, size) != 0 {
            return false;
        }
        let ok = waveOutWrite(h, &mut hdr, size) == 0;
        if ok {
            let until = Instant::now() + Duration::from_millis(400);
            while std::ptr::read_volatile(std::ptr::addr_of!(hdr.flags)) & WHDR_DONE == 0 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        waveOutReset(h);
        waveOutUnprepareHeader(h, &mut hdr, size);
        ok
    }
}

unsafe fn worker(rx: std::sync::mpsc::Receiver<()>) {
    let mut out: Option<isize> = None;
    loop {
        let got = match out {
            Some(_) => rx.recv_timeout(IDLE),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match got {
            Ok(()) => {
                // taps that came in while the last one played are one tap
                while rx.try_recv().is_ok() {}
                if out.is_none() {
                    out = unsafe { open_out() };
                }
                if let Some(h) = out {
                    if !unsafe { play(h) } {
                        unsafe {
                            waveOutClose(h);
                        }
                        out = None;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(h) = out.take() {
                    unsafe {
                        waveOutClose(h);
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Some(h) = out {
        unsafe {
            waveOutClose(h);
        }
    }
}
