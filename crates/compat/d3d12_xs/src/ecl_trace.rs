use compat_common::record;
use core::ffi::c_void;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::collections::{HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard, OnceLock};

const GDRR_SLOT: usize = 37;
const GET_DEVICE_SLOT: usize = 7;
const RELEASE_SLOT: usize = 2;
const RING_CAP: usize = 512;
const STUB_FIRST_SLOT: usize = 8;
const STUB_LAST_SLOT: usize = 90;
const REAL_FIRST_SLOT: usize = 8;
const REAL_LAST_SLOT: usize = 43;
const STUB_LEN: usize = 64;
const REAL_STUB_LEN: usize = 192;

#[derive(Clone, Copy)]
struct Entry {
    ts_ms: u64,
    tid: u32,
    slot: u32,
    gdrr: i32,
}

#[derive(Clone, Copy)]
struct RealCall {
    slot: u32,
    gdrr: i32,
    ts_ms: u64,
    ret: usize,
    args: [usize; 4],
    desc: [u8; 0x28],
    res_desc: [u8; 0x38],
    tid: u32,
    serialized: bool,
    exit_ts_ms: u64,
    exit_gdrr: i32,
}

std::thread_local! {
    static REAL_CALLS: std::cell::RefCell<Vec<RealCall>> = const { std::cell::RefCell::new(Vec::new()) };
    static IN_REAL_CALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SERIAL_GUARD: std::cell::RefCell<Option<MutexGuard<'static, ()>>> = const { std::cell::RefCell::new(None) };
}

struct Counters {
    calls: AtomicUsize,
    flips: AtomicUsize,
    summaries: AtomicUsize,
}

impl Counters {
    const fn new() -> Counters {
        Counters { calls: AtomicUsize::new(0), flips: AtomicUsize::new(0), summaries: AtomicUsize::new(0) }
    }
}

static REAL_DEVICE: AtomicUsize = AtomicUsize::new(0);
static RING: Mutex<Option<VecDeque<Entry>>> = Mutex::new(None);
static REAL_RING: Mutex<Option<VecDeque<Entry>>> = Mutex::new(None);
static WRAP_COUNTERS: Counters = Counters::new();
static REAL_COUNTERS: Counters = Counters::new();
static REAL_EXIT_FLIPS: AtomicUsize = AtomicUsize::new(0);
static STUB_ADDRS: OnceLock<Vec<usize>> = OnceLock::new();
static STUB_COUNT: OnceLock<usize> = OnceLock::new();
static REAL_STUB_ADDRS: OnceLock<Vec<usize>> = OnceLock::new();
static REAL_STUB_COUNT: OnceLock<usize> = OnceLock::new();
static SERIAL_LOCK: Mutex<()> = Mutex::new(());
static SERIAL_ON: OnceLock<bool> = OnceLock::new();
static SERIAL_FLIPS: AtomicUsize = AtomicUsize::new(0);
static NESTED_CALLS: AtomicUsize = AtomicUsize::new(0);
static SLOT_LOG_ON: OnceLock<bool> = OnceLock::new();
static CALL_LOG_LINES: AtomicUsize = AtomicUsize::new(0);
static CALL_HISTORY: Mutex<Option<VecDeque<String>>> = Mutex::new(None);
static SERIALIZED_CALLS: AtomicUsize = AtomicUsize::new(0);
static FIRST_SERIALIZED_FLIP: AtomicUsize = AtomicUsize::new(0);
static POST_FLIP_CALLS: AtomicUsize = AtomicUsize::new(0);
static REMOVAL_SUMMARY: AtomicUsize = AtomicUsize::new(0);
const CALL_LOG_CAP: usize = 400;
const CALL_HISTORY_CAP: usize = 400;

extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn VirtualAlloc(addr: *mut c_void, size: usize, typ: u32, protect: u32) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
    fn VirtualQuery(addr: *const c_void, buf: *mut c_void, len: usize) -> usize;
    fn FlushInstructionCache(proc: *mut c_void, addr: *const c_void, size: usize) -> i32;
}

unsafe fn find_module_base(addr: usize) -> usize {
    let mut p = addr & !0xFFFusize;
    for _ in 0..0x2000usize {
        if !unsafe { readable(p, 2) } {
            return 0;
        }
        if unsafe { core::ptr::read_unaligned(p as *const u16) } == 0x5A4D {
            return p;
        }
        if p < 0x10000 {
            return 0;
        }
        p -= 0x1000;
    }
    0
}

unsafe fn readable(ptr: usize, len: usize) -> bool {
    if ptr == 0 || len == 0 {
        return false;
    }
    let mut mbi = [0u8; 0x30];
    let r = unsafe { VirtualQuery(ptr as *const c_void, mbi.as_mut_ptr() as *mut c_void, mbi.len()) };
    if r != mbi.len() {
        return false;
    }
    let base = usize::from_le_bytes(mbi[0x00..0x08].try_into().unwrap());
    let region = usize::from_le_bytes(mbi[0x18..0x20].try_into().unwrap());
    let state = u32::from_le_bytes(mbi[0x20..0x24].try_into().unwrap());
    let protect = u32::from_le_bytes(mbi[0x24..0x28].try_into().unwrap());
    state & 0x1000 != 0 && protect & 0x101 == 0 && ptr >= base && ptr.saturating_add(len) <= base.saturating_add(region)
}

const IID_DEVICE: crate::device_wrap::Guid = crate::device_wrap::Guid {
    d1: 0x1898_19f1, d2: 0x1db6, d3: 0x4b57, d4: [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
};

static LAST_GDRR: AtomicI32 = AtomicI32::new(0);
static CHANGED_LINES: AtomicUsize = AtomicUsize::new(0);
static OK_LINES: AtomicUsize = AtomicUsize::new(0);
static ALREADY_LINES: AtomicUsize = AtomicUsize::new(0);
static PRESENT_LINES: AtomicUsize = AtomicUsize::new(0);
static OK_SEEN: Mutex<Option<HashSet<(String, usize, i32)>>> = Mutex::new(None);

unsafe fn vslot(obj: *mut c_void, i: usize) -> usize {
    unsafe { *(*(obj as *const *const usize)).add(i) }
}

pub unsafe fn gdrr(device: *mut c_void) -> i32 {
    if device.is_null() {
        return 0;
    }
    let p = unsafe { vslot(device, GDRR_SLOT) };
    if p == 0 {
        return 0;
    }
    let f: unsafe extern "system" fn(*mut c_void) -> i32 = unsafe { core::mem::transmute(p) };
    unsafe { f(device) }
}

pub unsafe fn device_of_queue(queue: *mut c_void) -> *mut c_void {
    if queue.is_null() {
        return core::ptr::null_mut();
    }
    let p = unsafe { vslot(queue, GET_DEVICE_SLOT) };
    if p == 0 {
        return core::ptr::null_mut();
    }
    let f: unsafe extern "system" fn(*mut c_void, *const crate::device_wrap::Guid, *mut *mut c_void) -> i32 = unsafe { core::mem::transmute(p) };
    let mut device: *mut c_void = core::ptr::null_mut();
    if unsafe { f(queue, &IID_DEVICE, &mut device) } < 0 {
        return core::ptr::null_mut();
    }
    device
}

unsafe fn queue_gdrr(queue: *mut c_void) -> i32 {
    let device = unsafe { device_of_queue(queue) };
    if device.is_null() {
        return 0;
    }
    let g = unsafe { gdrr(device) };
    let p = unsafe { vslot(device, RELEASE_SLOT) };
    if p != 0 {
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { core::mem::transmute(p) };
        unsafe { release(device) };
    }
    g
}

pub unsafe fn before(site: &str, queue: *mut c_void, title: &[*mut c_void], real: &[*mut c_void]) -> i32 {
    let g = unsafe { queue_gdrr(queue) };
    LAST_GDRR.store(g, Ordering::Relaxed);
    if g != 0 && ALREADY_LINES.fetch_add(1, Ordering::Relaxed) < 12 {
        record("d3d12_xs", "ecl_trace", &format!("submit ({site}) queue={queue:p} title={} real={} starts with GDRR {g:#010x} (device already removed)", title.len(), real.len()));
    }
    g
}

pub unsafe fn after(site: &str, queue: *mut c_void, lists: &[*mut c_void], before_gdrr: i32) {
    let g = unsafe { queue_gdrr(queue) };
    LAST_GDRR.store(g, Ordering::Relaxed);
    let n = lists.len();
    let first = lists.first().copied().unwrap_or(core::ptr::null_mut());
    if g != before_gdrr {
        if CHANGED_LINES.fetch_add(1, Ordering::Relaxed) < 40 {
            record("d3d12_xs", "ecl_trace", &format!("({site}) queue={queue:p} lists={n} first={first:p} GDRR {before_gdrr:#010x} -> {g:#010x}"));
        }
        return;
    }
    if g != 0 {
        return;
    }
    let key = (site.to_string(), n, g);
    let fresh = OK_SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(key);
    if fresh && OK_LINES.fetch_add(1, Ordering::Relaxed) < 200 {
        record("d3d12_xs", "ecl_trace", &format!("submit ok ({site}) queue={queue:p} n={n} first={first:p} gdrr=0x0"));
    }
}

pub unsafe fn present(queue: *mut c_void, call: usize) {
    let g = unsafe { queue_gdrr(queue) };
    if (call < 8 || g != 0) && PRESENT_LINES.fetch_add(1, Ordering::Relaxed) < 24 {
        record("d3d12_xs", "ecl_trace", &format!("PresentX #{call} queue={queue:p} gdrr={g:#010x}"));
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn serial_on() -> bool {
    *SERIAL_ON.get_or_init(|| std::env::var_os("TOMBOX_SLOT_TRACE_SERIAL").is_some())
}

fn slot_log_on() -> bool {
    *SLOT_LOG_ON.get_or_init(|| std::env::var_os("TOMBOX_SLOT_TRACE_LOG").is_some())
}

fn call_text(c: &RealCall) -> String {
    format!(
        "[CALL] slot={} tid={} entry_ts={} entry_gdrr={:#x} exit_ts={} exit_gdrr={:#x} args=[{:#x},{:#x},{:#x},{:#x}]",
        c.slot, c.tid, c.ts_ms, c.gdrr, c.exit_ts_ms, c.exit_gdrr, c.args[0], c.args[1], c.args[2], c.args[3]
    )
}

fn push_call_history(text: String) {
    let mut guard = CALL_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    let ring = guard.get_or_insert_with(|| VecDeque::with_capacity(CALL_HISTORY_CAP));
    if ring.len() == CALL_HISTORY_CAP {
        ring.pop_front();
    }
    ring.push_back(text);
}

fn call_history_back() -> String {
    CALL_HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|r| r.back().cloned())
        .unwrap_or_else(|| "none".to_string())
}

fn dump_call_history() {
    let lines: Vec<String> = {
        let guard = CALL_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|r| r.iter().cloned().collect()).unwrap_or_default()
    };
    for line in lines {
        record("d3d12_xs", "real_slot_trace", &line);
    }
}

unsafe fn real_gdrr() -> i32 {
    let dev = REAL_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    if dev.is_null() {
        return 0;
    }
    let p = unsafe { vslot(dev, GDRR_SLOT) };
    if p == 0 {
        return 0;
    }
    let f: unsafe extern "system" fn(*mut c_void) -> i32 = unsafe { core::mem::transmute(p) };
    unsafe { f(dev) }
}

pub unsafe fn set_real_device(dev: *mut c_void) {
    REAL_DEVICE.store(dev as usize, Ordering::Release);
}

fn slot_list(ring: &VecDeque<Entry>, take: usize) -> String {
    let mut s = String::new();
    for (i, e) in ring.iter().skip(ring.len().saturating_sub(take)).enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{}/{}", e.slot, e.tid));
    }
    s
}

fn ring_note(ring_slot: &'static Mutex<Option<VecDeque<Entry>>>, counters: &'static Counters, tag: &str, after: &str, before: &str, slot: u32, gdrr: i32, ts_ms: u64) {
    let entry = Entry { ts_ms, tid: unsafe { GetCurrentThreadId() }, slot, gdrr };
    let calls = counters.calls.fetch_add(1, Ordering::Relaxed) + 1;
    let mut flip: Option<String> = None;
    let mut summary: Option<String> = None;
    {
        let mut guard = ring_slot.lock().unwrap_or_else(|e| e.into_inner());
        let ring = guard.get_or_insert_with(|| VecDeque::with_capacity(RING_CAP));
        let prev = ring.back().copied();
        if ring.len() == RING_CAP {
            ring.pop_front();
        }
        ring.push_back(entry);
        match prev {
            Some(p) if gdrr != 0 && p.gdrr == 0 => {
                if counters.flips.fetch_add(1, Ordering::Relaxed) < 8 {
                    flip = Some(format!(
                        "GDRR flipped after {after} slot {}; before {before}slot {} gdrr={gdrr:#010x}; prev ts={} tid={}; now ts={} tid={}; ring tail: {}",
                        p.slot, slot, p.ts_ms, p.tid, entry.ts_ms, entry.tid, slot_list(ring, 24)
                    ));
                }
            }
            Some(_) if gdrr == 0 && calls % 256 == 0 => {
                if counters.summaries.fetch_add(1, Ordering::Relaxed) < 4 {
                    summary = Some(format!("{tag} heartbeat after {calls} device calls: GDRR still 0; recent slots: {}", slot_list(ring, 12)));
                }
            }
            None if gdrr != 0 => {
                if counters.flips.fetch_add(1, Ordering::Relaxed) < 8 {
                    flip = Some(format!("{tag}: first call slot {slot} already sees gdrr={gdrr:#010x}; ring tail: {}", slot_list(ring, 24)));
                }
            }
            _ => {}
        }
    }
    if let Some(text) = flip {
        record("d3d12_xs", tag, &text);
    } else if let Some(text) = summary {
        record("d3d12_xs", tag, &text);
    }
}

pub unsafe extern "C" fn note_device_slot(slot: u32) {
    let gdrr = unsafe { real_gdrr() };
    ring_note(&RING, &WRAP_COUNTERS, "slot_trace", "device", "", slot, gdrr, now_ms());
}

const REAL_CREATE_SRV_SLOT: u32 = 18;

unsafe fn resource_desc(res: *mut c_void) -> [u8; 0x38] {
    let mut d = [0u8; 0x38];
    if res.is_null() {
        return d;
    }
    let p = unsafe { vslot(res, 10) };
    if p == 0 {
        return d;
    }
    let f: unsafe extern "system" fn(*mut c_void, *mut u8) -> *mut u8 = unsafe { core::mem::transmute(p) };
    unsafe { f(res, d.as_mut_ptr()) };
    d
}

pub unsafe extern "C" fn note_real_slot_entry(slot: u32, caller: usize, a3: usize, a2: usize, a1: usize, a0: usize) {
    let mut serialized = false;
    if serial_on() {
        if IN_REAL_CALL.with(|f| f.get()) {
            NESTED_CALLS.fetch_add(1, Ordering::Relaxed);
        } else {
            IN_REAL_CALL.with(|f| f.set(true));
            let guard = match SERIAL_LOCK.try_lock() {
                Ok(g) => g,
                Err(_) => SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
            };
            SERIAL_GUARD.with(|s| s.borrow_mut().replace(guard));
            serialized = true;
        }
    }
    let gdrr = unsafe { real_gdrr() };
    let ts_ms = now_ms();
    let desc = [0u8; 0x28];
    let res_desc = [0u8; 0x38];
    let tid = unsafe { GetCurrentThreadId() };
    if gdrr != 0 && serialized && FIRST_SERIALIZED_FLIP.load(Ordering::Relaxed) == 0 && REMOVAL_SUMMARY.fetch_add(1, Ordering::Relaxed) == 0 {
        let nested = NESTED_CALLS.load(Ordering::Relaxed);
        let calls = SERIALIZED_CALLS.load(Ordering::Relaxed);
        let last = call_history_back();
        record("d3d12_xs", "real_slot_trace", &format!("NO SERIALIZED FLIP: first serialized call to see the removed device is slot {slot} tid={tid} entry_ts={ts_ms} gdrr={gdrr:#010x}; serialized_calls={calls} nested(not serialized)={nested}; last serialized call: {last}"));
        if slot_log_on() {
            dump_call_history();
        }
        crate::console_slots_dev2::dump_placed_view_descs("removal seen at a serialized entry");
    }
    REAL_CALLS.with(|s| s.borrow_mut().push(RealCall { slot, gdrr, ts_ms, ret: caller, args: [a0, a1, a2, a3], desc, res_desc, tid, serialized, exit_ts_ms: 0, exit_gdrr: 0 }));
    ring_note(&REAL_RING, &REAL_COUNTERS, "real_slot_trace", "real device", "real ", slot, gdrr, ts_ms);
}

pub unsafe extern "C" fn note_real_slot_exit(slot: u32) -> usize {
    let exit_gdrr = unsafe { real_gdrr() };
    let exit_ts = now_ms();
    let call = REAL_CALLS.with(|s| s.borrow_mut().pop());
    let Some(mut c) = call else {
        if IN_REAL_CALL.with(|f| f.replace(false)) {
            SERIAL_GUARD.with(|s| s.borrow_mut().take());
        }
        return 0;
    };
    c.exit_ts_ms = exit_ts;
    c.exit_gdrr = exit_gdrr;
    let flipped = exit_gdrr != 0 && c.gdrr == 0 && c.slot == slot;
    if c.serialized {
        SERIALIZED_CALLS.fetch_add(1, Ordering::Relaxed);
        if slot_log_on() {
            let text = call_text(&c);
            if CALL_LOG_LINES.fetch_add(1, Ordering::Relaxed) < CALL_LOG_CAP {
                record("d3d12_xs", "real_slot_trace", &text);
            }
            push_call_history(text);
        }
    }
    if flipped {
        let tail = {
            let mut guard = REAL_RING.lock().unwrap_or_else(|e| e.into_inner());
            let ring = guard.get_or_insert_with(|| VecDeque::with_capacity(RING_CAP));
            slot_list(ring, 24)
        };
        if c.serialized {
            if SERIAL_FLIPS.fetch_add(1, Ordering::Relaxed) < 8 {
                let (exe, dll) = unsafe { (GetModuleHandleW(core::ptr::null()) as usize, find_module_base(note_real_slot_exit as usize)) };
                let caller = format!("{:#x} (exe_base={exe:#x} dll_base={dll:#x})", c.ret);
                let nested = NESTED_CALLS.load(Ordering::Relaxed);
                let this = c.args[0];
                let a1 = c.args[1];
                let a2 = c.args[2];
                let a3 = c.args[3];
                record("d3d12_xs", "real_slot_trace", &format!("SERIALIZED GDRR flip DURING real device slot {slot} tid={}; args(real order)=[{this:#x}, {a1:#x}, {a2:#x}, {a3:#x}]; caller={caller}; nested(not serialized)={nested}; ring tail: {tail}", c.tid));
            }
            if FIRST_SERIALIZED_FLIP.fetch_add(1, Ordering::Relaxed) == 0 {
                record("d3d12_xs", "real_slot_trace", &format!("FIRST SERIALIZED FLIP: slot={slot} tid={} entry_ts={} entry_gdrr={:#x} exit_ts={exit_ts} exit_gdrr={exit_gdrr:#x} args=[{:#x},{:#x},{:#x},{:#x}]", c.tid, c.ts_ms, c.gdrr, c.args[0], c.args[1], c.args[2], c.args[3]));
                if slot_log_on() {
                    dump_call_history();
                }
                crate::console_slots_dev2::dump_placed_view_descs("first serialized flip");
            }
        } else if REAL_EXIT_FLIPS.fetch_add(1, Ordering::Relaxed) < 8 {
            let mut line = format!(
                "GDRR flipped DURING real device slot {slot}: entry ts={} gdrr=0x0 -> exit ts={exit_ts} gdrr={exit_gdrr:#010x}; args=[{:#x}, {:#x}, {:#x}, {:#x}]",
                c.ts_ms, c.args[0], c.args[1], c.args[2], c.args[3]
            );
            if slot == REAL_CREATE_SRV_SLOT {
                let (exe, dll) = unsafe { (GetModuleHandleW(core::ptr::null()) as usize, find_module_base(note_real_slot_exit as usize)) };
                let res_vtbl = if unsafe { readable(c.args[1], 8) } { unsafe { core::ptr::read_unaligned(c.args[1] as *const usize) } } else { 0 };
                line.push_str(&format!(
                    "; pResource_vtbl={res_vtbl:#x}; caller={:#x} (exe_base={exe:#x} dll_base={dll:#x})",
                    c.ret
                ));
            }
            line.push_str(&format!("; ring tail: {tail}"));
            record("d3d12_xs", "real_slot_trace", &line);
        }
    } else if c.serialized && slot_log_on() && FIRST_SERIALIZED_FLIP.load(Ordering::Relaxed) != 0 && POST_FLIP_CALLS.fetch_add(1, Ordering::Relaxed) < 3 {
        record("d3d12_xs", "real_slot_trace", &call_text(&c));
    }
    if c.serialized {
        IN_REAL_CALL.with(|f| f.set(false));
        SERIAL_GUARD.with(|s| s.borrow_mut().take());
    }
    c.ret
}

fn put(b: &mut [u8], o: &mut usize, bytes: &[u8]) {
    b[*o..*o + bytes.len()].copy_from_slice(bytes);
    *o += bytes.len();
}

fn stub_bytes(slot: u32, target: usize, note: usize) -> [u8; STUB_LEN] {
    let mut b = [0xCCu8; STUB_LEN];
    let mut o = 0usize;
    put(&mut b, &mut o, &[0x51]);
    put(&mut b, &mut o, &[0x52]);
    put(&mut b, &mut o, &[0x41, 0x50]);
    put(&mut b, &mut o, &[0x41, 0x51]);
    put(&mut b, &mut o, &[0x48, 0x83, 0xEC, 0x28]);
    put(&mut b, &mut o, &[0xB9]);
    put(&mut b, &mut o, &slot.to_le_bytes());
    put(&mut b, &mut o, &[0x48, 0xB8]);
    put(&mut b, &mut o, &(note as u64).to_le_bytes());
    put(&mut b, &mut o, &[0xFF, 0xD0]);
    put(&mut b, &mut o, &[0x48, 0x83, 0xC4, 0x28]);
    put(&mut b, &mut o, &[0x41, 0x59]);
    put(&mut b, &mut o, &[0x41, 0x58]);
    put(&mut b, &mut o, &[0x5A]);
    put(&mut b, &mut o, &[0x59]);
    put(&mut b, &mut o, &[0x48, 0xB8]);
    put(&mut b, &mut o, &(target as u64).to_le_bytes());
    put(&mut b, &mut o, &[0xFF, 0xE0]);
    b
}

fn stub_bytes_exit(slot: u32, target: usize, entry: usize, exit: usize) -> [u8; REAL_STUB_LEN] {
    let mut b = [0xCCu8; REAL_STUB_LEN];
    let mut o = 0usize;
    put(&mut b, &mut o, &[0x51]);
    put(&mut b, &mut o, &[0x52]);
    put(&mut b, &mut o, &[0x41, 0x50]);
    put(&mut b, &mut o, &[0x41, 0x51]);
    put(&mut b, &mut o, &[0x48, 0x83, 0xEC, 0x38]);
    put(&mut b, &mut o, &[0x48, 0x8B, 0x44, 0x24, 0x58]);
    put(&mut b, &mut o, &[0x48, 0x89, 0xC2]);
    put(&mut b, &mut o, &[0x4C, 0x8B, 0x44, 0x24, 0x38]);
    put(&mut b, &mut o, &[0x4C, 0x8B, 0x4C, 0x24, 0x40]);
    put(&mut b, &mut o, &[0x48, 0x8B, 0x44, 0x24, 0x48]);
    put(&mut b, &mut o, &[0x48, 0x89, 0x44, 0x24, 0x20]);
    put(&mut b, &mut o, &[0x48, 0x8B, 0x44, 0x24, 0x50]);
    put(&mut b, &mut o, &[0x48, 0x89, 0x44, 0x24, 0x28]);
    put(&mut b, &mut o, &[0xB9]);
    put(&mut b, &mut o, &slot.to_le_bytes());
    put(&mut b, &mut o, &[0x48, 0xB8]);
    put(&mut b, &mut o, &(entry as u64).to_le_bytes());
    put(&mut b, &mut o, &[0xFF, 0xD0]);
    put(&mut b, &mut o, &[0x48, 0x83, 0xC4, 0x38]);
    put(&mut b, &mut o, &[0x41, 0x59]);
    put(&mut b, &mut o, &[0x41, 0x58]);
    put(&mut b, &mut o, &[0x5A]);
    put(&mut b, &mut o, &[0x59]);
    put(&mut b, &mut o, &[0x48, 0x83, 0xC4, 0x08]);
    put(&mut b, &mut o, &[0x48, 0xB8]);
    put(&mut b, &mut o, &(target as u64).to_le_bytes());
    put(&mut b, &mut o, &[0xFF, 0xD0]);
    put(&mut b, &mut o, &[0x50]);
    put(&mut b, &mut o, &[0x52]);
    put(&mut b, &mut o, &[0x48, 0x83, 0xEC, 0x40]);
    put(&mut b, &mut o, &[0xF3, 0x0F, 0x7F, 0x44, 0x24, 0x20]);
    put(&mut b, &mut o, &[0xF3, 0x0F, 0x7F, 0x4C, 0x24, 0x30]);
    put(&mut b, &mut o, &[0xB9]);
    put(&mut b, &mut o, &slot.to_le_bytes());
    put(&mut b, &mut o, &[0x48, 0xB8]);
    put(&mut b, &mut o, &(exit as u64).to_le_bytes());
    put(&mut b, &mut o, &[0xFF, 0xD0]);
    put(&mut b, &mut o, &[0x49, 0x89, 0xC3]);
    put(&mut b, &mut o, &[0xF3, 0x0F, 0x6F, 0x44, 0x24, 0x20]);
    put(&mut b, &mut o, &[0xF3, 0x0F, 0x6F, 0x4C, 0x24, 0x30]);
    put(&mut b, &mut o, &[0x48, 0x83, 0xC4, 0x40]);
    put(&mut b, &mut o, &[0x5A]);
    put(&mut b, &mut o, &[0x58]);
    put(&mut b, &mut o, &[0x41, 0xFF, 0xE3]);
    b
}

pub unsafe fn install_device_stubs(v: &mut [usize]) -> usize {
    if let Some(n) = STUB_COUNT.get() {
        return *n;
    }
    let stubs: Vec<usize> = (STUB_FIRST_SLOT..=STUB_LAST_SLOT).filter(|&s| s != GDRR_SLOT).filter(|&s| s < v.len() && v[s] != 0).collect();
    let total = stubs.len() * STUB_LEN;
    let arena = if total == 0 { core::ptr::null_mut() } else { unsafe { VirtualAlloc(core::ptr::null_mut(), total, 0x3000, 0x40) } };
    if arena.is_null() {
        record("d3d12_xs", "slot_trace", "device slot trace: stub arena VirtualAlloc failed, not armed");
        let _ = STUB_COUNT.set(0);
        return 0;
    }
    let base = arena as usize;
    let note = note_device_slot as usize;
    let mut addrs = Vec::with_capacity(stubs.len());
    for (i, &slot) in stubs.iter().enumerate() {
        let addr = base + i * STUB_LEN;
        let bytes = stub_bytes(slot as u32, v[slot], note);
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, STUB_LEN) };
        addrs.push(addr);
        v[slot] = addr;
    }
    unsafe { FlushInstructionCache(GetCurrentProcess(), arena as *const c_void, total) };
    let n = addrs.len();
    let _ = STUB_ADDRS.set(addrs);
    let _ = STUB_COUNT.set(n);
    n
}

pub unsafe fn install_real_device_stubs(real: *mut c_void) -> usize {
    if let Some(n) = REAL_STUB_COUNT.get() {
        return *n;
    }
    if real.is_null() {
        let _ = REAL_STUB_COUNT.set(0);
        return 0;
    }
    let vt = unsafe { *(real as *const *const usize) } as *mut usize;
    if vt.is_null() {
        let _ = REAL_STUB_COUNT.set(0);
        return 0;
    }
    let stubs: Vec<usize> = (REAL_FIRST_SLOT..=REAL_LAST_SLOT).filter(|&s| s != GDRR_SLOT).filter(|&s| unsafe { *vt.add(s) } != 0).collect();
    let total = stubs.len() * REAL_STUB_LEN;
    let arena = if total == 0 { core::ptr::null_mut() } else { unsafe { VirtualAlloc(core::ptr::null_mut(), total, 0x3000, 0x40) } };
    if arena.is_null() {
        record("d3d12_xs", "real_slot_trace", "real device slot trace: stub arena VirtualAlloc failed, not armed");
        let _ = REAL_STUB_COUNT.set(0);
        return 0;
    }
    let base = arena as usize;
    let entry = note_real_slot_entry as usize;
    let exit = note_real_slot_exit as usize;
    let page = vt as usize & !0xFFFusize;
    let end = (vt as usize + (REAL_LAST_SLOT + 1) * 8 + 0xFFFusize) & !0xFFFusize;
    let mut old = 0u32;
    if unsafe { VirtualProtect(page as *mut c_void, end - page, 0x04, &mut old) } == 0 {
        record("d3d12_xs", "real_slot_trace", &format!("real device slot trace: VirtualProtect of the vtable {page:#x}..{end:#x} failed, not armed"));
        let _ = REAL_STUB_COUNT.set(0);
        return 0;
    }
    let mut addrs = Vec::with_capacity(stubs.len());
    for (i, &slot) in stubs.iter().enumerate() {
        let addr = base + i * REAL_STUB_LEN;
        let target = unsafe { *vt.add(slot) };
        let bytes = stub_bytes_exit(slot as u32, target, entry, exit);
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, REAL_STUB_LEN) };
        addrs.push(addr);
        unsafe { *vt.add(slot) = addr };
    }
    unsafe { FlushInstructionCache(GetCurrentProcess(), arena as *const c_void, total) };
    let mut tmp = 0u32;
    unsafe { VirtualProtect(page as *mut c_void, end - page, old, &mut tmp) };
    let n = addrs.len();
    let _ = REAL_STUB_ADDRS.set(addrs);
    let _ = REAL_STUB_COUNT.set(n);
    n
}
