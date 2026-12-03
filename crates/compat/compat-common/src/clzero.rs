use core::cell::Cell;
use core::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
const STATUS_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
const MEM_COMMIT: u32 = 0x1000;
const PAGE_WRITABLE: u32 = 0x04 | 0x08 | 0x40 | 0x80;

#[link(name = "kernel32")]
extern "system" {
    fn AddVectoredExceptionHandler(first: u32, handler: unsafe extern "system" fn(*mut *mut u8) -> i32) -> *mut c_void;
    fn VirtualQuery(addr: *const c_void, info: *mut [u8; 48], len: usize) -> usize;
}

thread_local! {
    static IN_HANDLER: Cell<bool> = const { Cell::new(false) };
}

static EMULATED: AtomicUsize = AtomicUsize::new(0);
static SKIPPED_ONCE: AtomicBool = AtomicBool::new(false);

unsafe fn rd_u32(p: *const u8) -> u32 {
    core::ptr::read_unaligned(p as *const u32)
}

unsafe fn rd_u64(p: *const u8) -> u64 {
    core::ptr::read_unaligned(p as *const u64)
}

unsafe fn wr_u64(p: *mut u8, v: u64) {
    core::ptr::write_unaligned(p as *mut u64, v);
}

unsafe fn range_writable(addr: usize, len: usize) -> bool {
    let mut cur = addr;
    let end = usize::checked_add(addr, len).unwrap_or(usize::MAX);
    while cur < end {
        let mut info = [0u8; 48];
        if VirtualQuery(cur as *const c_void, &mut info, 48) == 0 {
            return false;
        }
        let base = rd_u64(info.as_ptr()) as usize;
        let size = rd_u64(info.as_ptr().add(0x18)) as usize;
        let state = rd_u32(info.as_ptr().add(0x20));
        let protect = rd_u32(info.as_ptr().add(0x24));
        if state != MEM_COMMIT || protect & PAGE_WRITABLE == 0 {
            return false;
        }
        let next = base.saturating_add(size);
        cur = if next > cur { next } else { cur + 1 };
    }
    true
}

unsafe fn emulate(record: *const u8, ctx: *mut u8) -> i32 {
    let rip = rd_u64(ctx.add(0xF8)) as usize;
    let rax = rd_u64(ctx.add(0x78));
    if rd_u64(record.add(0x10)) as usize != rip
        || core::ptr::read_unaligned(rip as *const u8) != 0x0F
        || core::ptr::read_unaligned((rip + 1) as *const u8) != 0x01
        || core::ptr::read_unaligned((rip + 2) as *const u8) != 0xFC
    {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let addr = rax as usize;
    if addr == 0 || !range_writable(addr, 0x40) {
        if !SKIPPED_ONCE.swap(true, Ordering::Relaxed) {
            crate::record_raw("clzero", "skipped", &format!(
                "addr=0x{addr:x} rip=0x{rip:x} not committed/writable - leaving to the next handler"));
        }
        return EXCEPTION_CONTINUE_SEARCH;
    }
    core::ptr::write_bytes(addr as *mut u8, 0, 0x40);
    wr_u64(ctx.add(0xF8), (rip + 3) as u64);
    let n = EMULATED.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 8 || n % 65536 == 0 {
        crate::record_raw("clzero", "emulated", &format!("n={n} addr=0x{addr:x} rip=0x{rip:x}"));
    }
    EXCEPTION_CONTINUE_EXECUTION
}

unsafe extern "system" fn handler(exception_pointers: *mut *mut u8) -> i32 {
    if exception_pointers.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let record = *exception_pointers;
    let context = *exception_pointers.add(1);
    if record.is_null() || context.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if rd_u32(record) != STATUS_ILLEGAL_INSTRUCTION {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if IN_HANDLER.with(|f| f.replace(true)) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let result = emulate(record, context);
    IN_HANDLER.with(|f| f.set(false));
    result
}

pub fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let hook = AddVectoredExceptionHandler(1, handler);
        if hook.is_null() {
            crate::record_raw("clzero", "install", "VEH install FAILED");
        } else {
            crate::record_raw("clzero", "install", "VEH installed");
        }
    });
}
