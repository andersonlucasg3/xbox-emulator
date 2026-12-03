use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

const LINE_CAP: u32 = 300;
const FAIL_CAP: u32 = 32;
const TRAP_CAP: u32 = 16;

struct Seen {
    lines: u32,
    keys: Vec<u64>,
}

static SEEN: Mutex<Seen> = Mutex::new(Seen { lines: 0, keys: Vec::new() });
static FAILS: AtomicU32 = AtomicU32::new(0);
static TRAPS: AtomicU32 = AtomicU32::new(0);

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("TOMBOX_XCRD_IO_TRACE").ok().as_deref() == Some("1"))
}

fn key(func: &str, hr: i32, bucket: u64) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in func.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= hr as u32 as u64;
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    h ^ bucket
}

pub fn trace(func: &str, hr: i32, bucket: u64, detail: &str) {
    if !enabled() {
        return;
    }
    if hr < 0 {
        if FAILS.fetch_add(1, Ordering::Relaxed) < FAIL_CAP {
            crate::log("io-trace", &format!("{func} hr={hr:#010x} {detail}"));
        }
        return;
    }
    let k = key(func, hr, bucket);
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.keys.contains(&k) {
            return;
        }
        if seen.lines >= LINE_CAP {
            return;
        }
        seen.lines += 1;
        seen.keys.push(k);
    }
    crate::log("io-trace", &format!("{func} hr={hr:#010x} {detail}"));
}

pub fn trap(iface: &str, slot: usize) {
    if !enabled() {
        return;
    }
    if TRAPS.fetch_add(1, Ordering::Relaxed) < TRAP_CAP {
        crate::log("io-trap", &format!("{iface} slot {slot} -> E_NOTIMPL"));
    }
}
