use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use compat_common::record;

use crate::device_wrap::Guid;

const M: &str = "d3d12_xs";
const IID_INFO_QUEUE: Guid =
    Guid { d1: 0x0742_a90b, d2: 0xc387, d3: 0x483f, d4: [0xb9, 0x46, 0x30, 0xa7, 0xe4, 0xe6, 0x14, 0x58] };
const SLOT_QUERY_INTERFACE: usize = 0;
const SLOT_GET_MESSAGE: usize = 5;
const SLOT_GET_NUM_STORED_MESSAGES: usize = 8;
const SLOT_CLEAR_STORED_MESSAGES: usize = 4;
const MAX_LINES_PER_DUMP: usize = 120;
const MAX_LINES_TOTAL: usize = 800;
const MAX_DESCRIPTION: usize = 1 << 16;
const MAX_TEXT: usize = 400;

static QUEUE: AtomicUsize = AtomicUsize::new(0);
static ATTACH_LOGGED: AtomicBool = AtomicBool::new(false);
static DUMPED: AtomicUsize = AtomicUsize::new(0);
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[repr(C)]
struct Message {
    category: u32,
    severity: u32,
    id: u32,
    description: *const u8,
    description_byte_length: usize,
}

unsafe fn slot(obj: *mut c_void, i: usize) -> usize {
    unsafe { *(*(obj as *const *const usize)).add(i) }
}

fn enabled() -> bool {
    std::env::var("TOMBOX_D3D12_DEBUG").is_ok()
}

pub unsafe fn on_device(real: *mut c_void) {
    if !enabled() || real.is_null() {
        return;
    }
    let qi: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
        unsafe { core::mem::transmute(slot(real, SLOT_QUERY_INTERFACE)) };
    let mut iq: *mut c_void = core::ptr::null_mut();
    let hr = unsafe { qi(real, &IID_INFO_QUEUE, &mut iq) };
    if hr < 0 || iq.is_null() {
        if !ATTACH_LOGGED.swap(true, Ordering::AcqRel) {
            record(M, "d3d12.debug", &format!("ID3D12InfoQueue unavailable on the real device hr={hr:#010x}: debug-layer messages are not readable programmatically"));
        }
        return;
    }
    QUEUE.store(iq as usize, Ordering::Release);
    if !ATTACH_LOGGED.swap(true, Ordering::AcqRel) {
        record(M, "d3d12.debug", &format!("ID3D12InfoQueue {iq:p} attached; validation messages are read from its stored-message queue"));
    }
}

fn sanitize(p: *const u8, n: usize) -> String {
    if p.is_null() || n == 0 || n > MAX_DESCRIPTION {
        return String::new();
    }
    let bytes = unsafe { core::slice::from_raw_parts(p, n) };
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    let s = String::from_utf8_lossy(&bytes[..end]).replace('\r', " ").replace('\n', " | ");
    if s.len() > MAX_TEXT {
        let mut t: String = s.chars().take(MAX_TEXT).collect();
        t.push_str("...");
        t
    } else {
        s
    }
}

pub unsafe fn dump_new(tag: &str) {
    let iq = QUEUE.load(Ordering::Acquire) as *mut c_void;
    if iq.is_null() || DUMPED.load(Ordering::Acquire) >= MAX_LINES_TOTAL {
        return;
    }
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let count: unsafe extern "system" fn(*mut c_void) -> u64 = unsafe { core::mem::transmute(slot(iq, SLOT_GET_NUM_STORED_MESSAGES)) };
    let get: unsafe extern "system" fn(*mut c_void, u64, *mut u8, *mut usize) -> i32 = unsafe { core::mem::transmute(slot(iq, SLOT_GET_MESSAGE)) };
    let clear: unsafe extern "system" fn(*mut c_void) = unsafe { core::mem::transmute(slot(iq, SLOT_CLEAR_STORED_MESSAGES)) };
    let n = unsafe { count(iq) } as usize;
    let budget = MAX_LINES_TOTAL - DUMPED.load(Ordering::Acquire);
    let want = n.min(MAX_LINES_PER_DUMP).min(budget);
    let first = n.saturating_sub(want);
    record(M, "d3d12.debug", &format!("{tag}: {n} stored validation message(s), dumping {want}"));
    let mut dumped = 0usize;
    for i in first..n {
        if dumped >= budget {
            break;
        }
        let mut len = 0usize;
        if unsafe { get(iq, i as u64, core::ptr::null_mut(), &mut len) } < 0 || len < core::mem::size_of::<Message>() || len > MAX_DESCRIPTION {
            continue;
        }
        let mut buf = vec![0u8; len];
        if unsafe { get(iq, i as u64, buf.as_mut_ptr(), &mut len) } < 0 {
            continue;
        }
        let m = unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const Message) };
        record(M, "d3d12.debug", &format!("{tag} #{i} sev={} cat={} id={}: {}", m.severity, m.category, m.id, sanitize(m.description, m.description_byte_length)));
        dumped += 1;
    }
    unsafe { clear(iq) };
    DUMPED.fetch_add(dumped, Ordering::AcqRel);
}

pub unsafe fn note_removal() {
    unsafe { dump_new("before-removal") };
}
