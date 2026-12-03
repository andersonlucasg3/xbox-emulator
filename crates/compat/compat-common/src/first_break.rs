use core::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const STATUS_BREAKPOINT: u32 = 0x8000_0003;
const STATUS_ACCESS_VIOLATION: u32 = 0xC000_0005;
const MEM_COMMIT: u32 = 0x1000;
const PAGE_GUARD: u32 = 0x100;
const PAGE_NOACCESS: u32 = 0x01;

#[link(name = "kernel32")]
extern "system" {
    fn AddVectoredExceptionHandler(first: u32, handler: unsafe extern "system" fn(*mut *mut u8) -> i32) -> *mut c_void;
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleW(name: *const u16) -> *mut u8;
    fn GetModuleHandleExW(flags: u32, addr: *const u16, out: *mut *mut c_void) -> i32;
    fn VirtualQuery(addr: *const c_void, info: *mut [u8; 48], len: usize) -> usize;
}

#[link(name = "ntdll")]
extern "system" {
    fn RtlLookupFunctionEntry(control_pc: u64, image_base: *mut u64, history: *mut c_void) -> *const u32;
    fn RtlVirtualUnwind(
        handler_type: u32,
        image_base: u64,
        control_pc: u64,
        function_entry: *mut c_void,
        context: *mut u8,
        handler_data: *mut *mut c_void,
        establisher_frame: *mut u64,
        context_pointers: *mut c_void,
    ) -> *mut c_void;
}

const MODS: usize = 4;
static mut MOD_BASE: [u64; MODS] = [0; MODS];
static mut MOD_END: [u64; MODS] = [0; MODS];
static mut MOD_NAME: [&str; MODS] = ["", "", "", ""];
static FIRED: AtomicBool = AtomicBool::new(false);
static AV_FIRED: AtomicBool = AtomicBool::new(false);

fn log_access_violation() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("TOMBOX_LOG_AV").ok().as_deref() == Some("1"))
}

unsafe fn rd_u32(p: *const u8) -> u32 {
    core::ptr::read_unaligned(p as *const u32)
}

unsafe fn rd_u64(p: *const u8) -> u64 {
    core::ptr::read_unaligned(p as *const u64)
}

unsafe fn wr_u64(p: *mut u8, v: u64) {
    core::ptr::write_unaligned(p as *mut u64, v);
}

unsafe fn image_size(base: u64) -> u64 {
    if base == 0 {
        return 0;
    }
    let p = base as *const u8;
    let lfanew = rd_u32(p.add(0x3C)) as usize;
    rd_u32(p.add(lfanew + 0x50)) as u64
}

unsafe fn add_module(idx: usize, base: u64, name: &'static str) {
    if idx < MODS && base != 0 {
        MOD_BASE[idx] = base;
        MOD_END[idx] = base + image_size(base).max(0x1000);
        MOD_NAME[idx] = name;
    }
}

unsafe fn module_addr(mod_idx: *mut usize, addr: u64) -> Option<u64> {
    let mut i = 0;
    while i < MODS {
        let base = MOD_BASE[i];
        if base != 0 && addr >= base && addr < MOD_END[i] {
            *mod_idx = i;
            return Some(addr - base);
        }
        i += 1;
    }
    None
}

unsafe fn site(addr: u64) -> String {
    let mut idx = 0usize;
    match module_addr(&mut idx, addr) {
        Some(rva) => format!("{}+0x{rva:x}", MOD_NAME[idx]),
        None => format!("0x{addr:x}"),
    }
}

unsafe fn read_ptr(addr: u64) -> Option<u64> {
    if addr < 0x10000 {
        return None;
    }
    let mut info = [0u8; 48];
    if VirtualQuery(addr as *const c_void, &mut info, 48) == 0 {
        return None;
    }
    let base = rd_u64(info.as_ptr()) as u64;
    let size = rd_u64(info.as_ptr().add(0x18)) as u64;
    let state = rd_u32(info.as_ptr().add(0x20));
    let protect = rd_u32(info.as_ptr().add(0x24));
    if state != MEM_COMMIT || protect & (PAGE_GUARD | PAGE_NOACCESS) != 0 {
        return None;
    }
    if addr < base || addr + 8 > base.saturating_add(size) {
        return None;
    }
    Some(core::ptr::read_unaligned(addr as *const u64))
}

unsafe fn walk(context: *mut u8, out: &mut String) {
    let mut ctx = [0u8; 1232];
    core::ptr::copy_nonoverlapping(context, ctx.as_mut_ptr(), 1232);
    let mut frame = 0u32;
    while frame < 9 {
        let pc = rd_u64(ctx.as_ptr().add(0xF8));
        let rsp = rd_u64(ctx.as_ptr().add(0x98));
        if pc == 0 || rsp == 0 {
            break;
        }
        if frame > 0 {
            out.push(' ');
            out.push_str(&site(pc));
        }
        frame += 1;
        let mut image_base = 0u64;
        let entry = RtlLookupFunctionEntry(pc, &mut image_base, core::ptr::null_mut());
        if entry.is_null() {
            let ret = match read_ptr(rsp) {
                Some(v) => v,
                None => break,
            };
            wr_u64(ctx.as_mut_ptr().add(0xF8), ret);
            wr_u64(ctx.as_mut_ptr().add(0x98), rsp.wrapping_add(8));
        } else {
            let mut handler_data: *mut c_void = core::ptr::null_mut();
            let mut establisher = 0u64;
            RtlVirtualUnwind(
                0,
                image_base,
                pc,
                entry as *mut c_void,
                ctx.as_mut_ptr(),
                &mut handler_data,
                &mut establisher,
                core::ptr::null_mut(),
            );
        }
    }
}

unsafe fn stack_scan(rsp: u64, out: &mut String) {
    let mut info = [0u8; 48];
    if VirtualQuery(rsp as *const c_void, &mut info, 48) == 0 {
        return;
    }
    let base = rd_u64(info.as_ptr()) as u64;
    let size = rd_u64(info.as_ptr().add(0x18)) as u64;
    let state = rd_u32(info.as_ptr().add(0x20));
    let protect = rd_u32(info.as_ptr().add(0x24));
    if state != MEM_COMMIT || protect & (PAGE_GUARD | PAGE_NOACCESS) != 0 {
        return;
    }
    let end = base.saturating_add(size).min(rsp.saturating_add(0x300));
    let mut addr = rsp;
    let mut shown = 0u32;
    while addr + 8 <= end && shown < 16 {
        let v = core::ptr::read_unaligned(addr as *const u64);
        let mut idx = 0usize;
        if let Some(rva) = module_addr(&mut idx, v) {
            out.push_str(&format!(" {}+0x{rva:x}", MOD_NAME[idx]));
            shown += 1;
        }
        addr += 8;
    }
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
    let code = rd_u32(record);
    let av = code == STATUS_ACCESS_VIOLATION && log_access_violation();
    if code != STATUS_BREAKPOINT && !av {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let fired = if av { &AV_FIRED } else { &FIRED };
    if fired.swap(true, Ordering::Relaxed) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let addr = rd_u64(record.add(0x10));
    let rsp = rd_u64(context.add(0x98));
    let kind = if av { "av" } else { "break" };
    let access = if av {
        let op = rd_u64(record.add(0x20));
        let fault = rd_u64(record.add(0x28));
        format!(" access={} fault=0x{fault:x}", if op == 1 { "write" } else if op == 8 { "execute" } else { "read" })
    } else {
        String::new()
    };
    let mut detail = format!("tid={} addr=0x{addr:x} site={} rsp=0x{rsp:x}{access} frames:", GetCurrentThreadId(), site(addr));
    walk(context, &mut detail);
    detail.push_str(" stack:");
    stack_scan(rsp, &mut detail);
    crate::record_raw("compat_common", kind, &detail);
    EXCEPTION_CONTINUE_SEARCH
}

pub fn install() {
    let breaks = std::env::var("TOMBOX_LOG_BREAK").ok().as_deref() == Some("1");
    if !breaks && !log_access_violation() {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let exe = GetModuleHandleW(core::ptr::null());
        add_module(0, exe as u64, "EXE");
        let mut own: *mut c_void = core::ptr::null_mut();
        GetModuleHandleExW(0x4 | 0x2, install as *const () as *const u16, &mut own);
        add_module(1, own as usize as u64, "self");
        let mut nt: *mut c_void = core::ptr::null_mut();
        GetModuleHandleExW(0x4 | 0x2, RtlLookupFunctionEntry as *const () as *const u16, &mut nt);
        add_module(2, nt as usize as u64, "ntdll.dll");
        let mut k32: *mut c_void = core::ptr::null_mut();
        GetModuleHandleExW(0x4 | 0x2, GetCurrentThreadId as *const () as *const u16, &mut k32);
        add_module(3, k32 as usize as u64, "kernel32.dll");
        let hook = AddVectoredExceptionHandler(1, handler);
        if hook.is_null() {
            crate::record_raw("compat_common", "break", "VEH install FAILED");
        } else {
            crate::record_raw("compat_common", "break", "VEH installed");
        }
    });
}
