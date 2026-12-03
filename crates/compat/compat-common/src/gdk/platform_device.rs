use core::ffi::c_void;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

const GET_DEVICE: usize = 0x968480;
const GET_DEVICE_BODY: usize = 0x968490;
const LOCAL_DEVICE: usize = 0x78f5e80;
const LOCAL_DEVICE_INIT: usize = 0x1d8e470;
const RELATIVE_CTOR: usize = 0x165fa50;
const TITLE_ALLOC: usize = 0x4f97130;
const REGISTER: usize = 0x1fb2210;
const DEVICE_SIZE: usize = 0x118;
const PARENT_OFF: usize = 0x08;
const PATH_OFF: usize = 0x10;
const PATH_MAX: usize = 0x100;
const PREFIX_LEN_OFF: usize = 0x110;
const FLAG_OFF: usize = 0x114;
const STUB_LEN: usize = 52;
const STUB_FLAG: usize = 51;
const VIEW_CALL_SITE: usize = 0x24996d9;
const VIEW_CTOR: usize = 0x5cac7f0;
const VIEW_RETURN: usize = 0x24996de;
const ATTACH_CALL_SITE: usize = 0x24996f2;
const ATTACH_RETURN: usize = 0x24996f7;
const ATTACH_TARGET: usize = 0x5cd3d50;
const MAGIC_CALL_SITE: usize = 0x249970b;
const MAGIC_RETURN: usize = 0x2499710;
const MAGIC_TARGET: usize = 0x51d2260;
const STORAGE_SINGLETON: usize = 0x78f5eb0;
const READ_API_SLOT: usize = 0x6793970;
const DEV_READ_SLOT_INDEX: usize = 0x50 / 8;
const READ_CHUNK: usize = 0x100000;
const PROBE_STUB_LEN: usize = 67;
const NAME: &[u8] = b"platform:/\0";
const PREFIX: &[u8] = b"platform:";
const MODULE: &str = "xmem";

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct RangeInfo {
    base: usize,
    alloc_base: usize,
    alloc_protect: u32,
    partition_id: u16,
    pad0: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    kind: u32,
    pad1: u32,
}

unsafe fn range_walk(start: usize, end: usize, fmt_cap: u32) -> (String, u32) {
    let mut s = String::new();
    let mut a = start;
    let mut n = 0u32;
    while a < end && n < 8192 {
        let mut m = RangeInfo::default();
        let q = VirtualQuery(a as *const c_void, &mut m as *mut RangeInfo as *mut c_void, core::mem::size_of::<RangeInfo>());
        if q == 0 {
            if n < fmt_cap {
                s.push_str(&format!(" [+{:#x} vqfail err={:#x}]", a - start, GetLastError()));
            }
            break;
        }
        if n < fmt_cap {
            s.push_str(&format!(" [+{:#x} b={:#x} ab={:#x} sz={:#x} st={:#x} pr={:#x} ty={:#x}]", a - start, m.base, m.alloc_base, m.region_size, m.state, m.protect, m.kind));
        }
        let next = m.base + m.region_size;
        if next <= a {
            break;
        }
        a = next;
        n += 1;
    }
    (s, n)
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetCurrentProcess() -> *mut c_void;
    fn VirtualAlloc(addr: *mut c_void, size: usize, typ: u32, protect: u32) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
    fn FlushInstructionCache(proc: *mut c_void, addr: *const c_void, size: usize) -> i32;
    fn RtlCaptureStackBackTrace(frames_to_skip: u32, frames_to_capture: u32, back_trace: *mut *mut c_void, hash: *mut u32) -> u16;
    fn GetLastError() -> u32;
    fn GetFileType(h: isize) -> u32;
    fn GetFinalPathNameByHandleW(h: isize, buf: *mut u16, n: u32, flags: u32) -> u32;
    fn VirtualQuery(addr: *const c_void, mbi: *mut c_void, len: usize) -> usize;
    fn SetFilePointer(h: isize, lo: i32, hi: *mut i32, method: u32) -> u32;
    fn VirtualFree(addr: *mut c_void, size: usize, typ: u32) -> i32;
}

static EXE_BASE: AtomicUsize = AtomicUsize::new(0);
static CAVE_FLAG: AtomicUsize = AtomicUsize::new(0);
static STATE: AtomicU8 = AtomicU8::new(0);
static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
static GETDEV_N: AtomicUsize = AtomicUsize::new(0);
static OPEN_N: AtomicUsize = AtomicUsize::new(0);
static ORIG_OPEN: AtomicUsize = AtomicUsize::new(0);
static ORIG_READ: AtomicUsize = AtomicUsize::new(0);
static ORIG_DEV_READ: AtomicUsize = AtomicUsize::new(0);

pub fn install() {
    if super::setting("map_platform").as_deref() != Some("1") {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe { install_once() });
}

fn root_path() -> Option<String> {
    if let Some(p) = super::setting("platform_root") {
        return Some(p.trim_end_matches(['\\', '/']).replace('\\', "/"));
    }
    let dir = super::title().dir.clone()?;
    Some(dir.join("platform_root").to_string_lossy().trim_end_matches(['\\', '/']).replace('\\', "/"))
}

unsafe fn image_size(base: usize) -> usize {
    let e_lfanew = core::ptr::read_unaligned((base + 0x3c) as *const u32) as usize;
    core::ptr::read_unaligned((base + e_lfanew + 0x50) as *const u32) as usize
}

unsafe fn alloc_cave(base: usize, target: usize) -> Option<usize> {
    let up = (base + image_size(base) + 0xffff) & !0xffffusize;
    let down = (base & !0xffffusize).wrapping_sub(0x10000);
    for i in 0..64usize {
        for cand in [up + i * 0x10000, down.wrapping_sub(i * 0x10000)] {
            let rel = (cand as i64) - ((target as i64) + 5);
            if !(i32::MIN as i64..=i32::MAX as i64).contains(&rel) {
                continue;
            }
            let p = VirtualAlloc(cand as *mut c_void, 0x1000, 0x3000, 0x40);
            if !p.is_null() {
                return Some(p as usize);
            }
        }
    }
    let any = VirtualAlloc(core::ptr::null_mut(), 0x1000, 0x3000, 0x40) as usize;
    let rel = (any as i64) - ((target as i64) + 5);
    if any != 0 && (i32::MIN as i64..=i32::MAX as i64).contains(&rel) {
        Some(any)
    } else {
        None
    }
}

unsafe fn build_stub(cave: usize, body: usize, probe: usize) -> [u8; STUB_LEN] {
    let mut s = [0u8; STUB_LEN];
    s[0] = 0x80;
    s[1] = 0x3d;
    let flag_disp = (STUB_FLAG as i32) - 7;
    s[2..6].copy_from_slice(&flag_disp.to_le_bytes());
    s[6] = 0x00;
    s[7] = 0x74;
    s[8] = (14i32 - 9i32) as u8;
    s[9] = 0xe9;
    let fast = ((body as i64) - ((cave as i64) + 14)) as i32;
    s[10..14].copy_from_slice(&fast.to_le_bytes());
    s[14] = 0x51;
    s[15] = 0x52;
    s[16] = 0x41;
    s[17] = 0x50;
    s[18] = 0x41;
    s[19] = 0x51;
    s[20..24].copy_from_slice(&[0x48, 0x83, 0xec, 0x28]);
    s[24] = 0x48;
    s[25] = 0xb8;
    s[26..34].copy_from_slice(&(probe as u64).to_le_bytes());
    s[34] = 0xff;
    s[35] = 0xd0;
    s[36..40].copy_from_slice(&[0x48, 0x83, 0xc4, 0x28]);
    s[40] = 0x41;
    s[41] = 0x59;
    s[42] = 0x41;
    s[43] = 0x58;
    s[44] = 0x5a;
    s[45] = 0x59;
    s[46] = 0xe9;
    let slow = ((body as i64) - ((cave as i64) + 51)) as i32;
    s[47..51].copy_from_slice(&slow.to_le_bytes());
    s
}

unsafe extern "system" fn view_probe(view: *mut u8, size: isize, flag: u32) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 16 {
        crate::record_raw(MODULE, "platform.view", &format!("view #{n} ptr={view:p} size={size:#x} flag={flag} callers:{}", callers(EXE_BASE.load(Ordering::Acquire))));
    }
}

unsafe extern "system" fn view_probe_post(view: *mut u8, result: usize) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n < 16 {
        let mapped = if view.is_null() { 0 } else { core::ptr::read_unaligned(view.add(0x10) as *const usize) };
        let head = if mapped == 0 { [0u8; 8] } else { core::ptr::read_unaligned(mapped as *const [u8; 8]) };
        let base = EXE_BASE.load(Ordering::Acquire);
        let used = core::ptr::read_unaligned((base + 0x9c3e0b4) as *const u32);
        let cap = core::ptr::read_unaligned((base + 0x9c3e0b8) as *const u32);
        let text: String = head.iter().map(|b| if b.is_ascii_graphic() { *b as char } else { '.' }).collect();
        crate::record_raw(MODULE, "platform.view", &format!("view #{n} result={result:#x} mapped={mapped:#x} head={head:02x?} '{text}' map_slots={used}/{cap}"));
    }
}

unsafe fn hook_view_call_site(base: usize, cave: usize) {
    let site = base + VIEW_CALL_SITE;
    let want_target = base + VIEW_CTOR;
    let bytes = core::ptr::read_unaligned(site as *const [u8; 5]);
    let rel_in = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let target = (site as isize + 5 + rel_in as isize) as usize;
    if bytes[0] != 0xe8 || target != want_target {
        crate::record_raw(MODULE, "platform.view", &format!("view hook skipped: EXE+{VIEW_CALL_SITE:#x} old={bytes:02x?} target={target:#x} (want E8 -> {want_target:#x})"));
        return;
    }
    let mut s = [0u8; 83];
    s[0] = 0x51;
    s[1] = 0x52;
    s[2] = 0x41;
    s[3] = 0x50;
    s[4] = 0x41;
    s[5] = 0x51;
    s[6..10].copy_from_slice(&[0x48, 0x83, 0xec, 0x20]);
    s[10] = 0x48;
    s[11] = 0xb8;
    s[12..20].copy_from_slice(&(view_probe as *const () as u64).to_le_bytes());
    s[20] = 0xff;
    s[21] = 0xd0;
    s[22..26].copy_from_slice(&[0x48, 0x83, 0xc4, 0x20]);
    s[26] = 0x41;
    s[27] = 0x59;
    s[28] = 0x41;
    s[29] = 0x58;
    s[30] = 0x5a;
    s[31] = 0x59;
    s[32..36].copy_from_slice(&[0x48, 0x83, 0xec, 0x20]);
    s[36] = 0x48;
    s[37] = 0xb8;
    s[38..46].copy_from_slice(&(want_target as u64).to_le_bytes());
    s[46] = 0xff;
    s[47] = 0xd0;
    s[48..52].copy_from_slice(&[0x48, 0x83, 0xc4, 0x20]);
    s[52..56].copy_from_slice(&[0x48, 0x83, 0xec, 0x20]);
    s[56..59].copy_from_slice(&[0x48, 0x89, 0xc2]);
    s[59..62].copy_from_slice(&[0x48, 0x89, 0xf1]);
    s[62] = 0x48;
    s[63] = 0xb8;
    s[64..72].copy_from_slice(&(view_probe_post as *const () as u64).to_le_bytes());
    s[72] = 0xff;
    s[73] = 0xd0;
    s[74..78].copy_from_slice(&[0x48, 0x83, 0xc4, 0x20]);
    s[78] = 0xe9;
    let back = ((base + VIEW_RETURN) as i64) - ((cave as i64) + 83);
    s[79..83].copy_from_slice(&(back as i32).to_le_bytes());
    core::ptr::copy_nonoverlapping(s.as_ptr(), cave as *mut u8, s.len());
    FlushInstructionCache(GetCurrentProcess(), cave as *const c_void, s.len());
    let mut old_protect = 0u32;
    if VirtualProtect(site as *mut c_void, 5, 0x40, &mut old_protect) == 0 {
        crate::record_raw(MODULE, "platform.view", &format!("view hook site EXE+{VIEW_CALL_SITE:#x} VirtualProtect failed"));
        return;
    }
    let mut patch = [0u8; 5];
    patch[0] = 0xe9;
    let rel = ((cave as i64) - ((site as i64) + 5)) as i32;
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    core::ptr::write_unaligned(site as *mut [u8; 5], patch);
    FlushInstructionCache(GetCurrentProcess(), site as *const c_void, 5);
    let mut tmp = 0u32;
    VirtualProtect(site as *mut c_void, 5, old_protect, &mut tmp);
    crate::record_raw(MODULE, "platform.view", &format!("view hook EXE+{VIEW_CALL_SITE:#x} -> cave {cave:#x} (rel {rel:#x}) patch={:02x?}", core::ptr::read_unaligned(site as *const [u8; 5])));
}

unsafe fn module_of(base: usize, addr: usize) -> String {
    if addr < 0x10000 {
        return "0".to_string();
    }
    if base != 0 && addr >= base && addr < base + image_size(base) {
        return format!("EXE+{:#x}", addr - base);
    }
    for name in ["xcrdapi.dll", "xg_xs.dll", "d3d12_xs.dll", "acphal.dll", "kernel32.dll", "kernelbase.dll", "gameos.xvd"] {
        let w: Vec<u16> = name.encode_utf16().chain(core::iter::once(0)).collect();
        let h = GetModuleHandleW(w.as_ptr()) as usize;
        if h != 0 && addr >= h && addr < h + image_size(h).max(0x100000) {
            return format!("{name}+{:#x}", addr - h);
        }
    }
    format!("{addr:#x}")
}

unsafe fn reader_state(reader: *mut u8) -> String {
    if reader.is_null() {
        return "reader=null".to_string();
    }
    let iface = core::ptr::read_unaligned(reader as *const usize);
    let handle = core::ptr::read_unaligned(reader.add(0x08) as *const usize);
    let buf = core::ptr::read_unaligned(reader.add(0x10) as *const usize);
    let pos = core::ptr::read_unaligned(reader.add(0x18) as *const u64);
    let used = core::ptr::read_unaligned(reader.add(0x20) as *const u32);
    let avail = core::ptr::read_unaligned(reader.add(0x24) as *const u32);
    let cap = core::ptr::read_unaligned(reader.add(0x28) as *const u32);
    let head = if buf < 0x10000 { 0 } else { core::ptr::read_unaligned(buf as *const u32) };
    let hsize = if handle < 0x10000 { 0 } else { core::ptr::read_unaligned((handle + 0x08) as *const u64) };
    let hpos = if handle < 0x10000 { 0 } else { core::ptr::read_unaligned((handle + 0x18) as *const u64) };
    format!("iface={iface:#x} handle={handle:#x} buf={buf:#x} pos={pos:#x} used={used:#x} avail={avail:#x} cap={cap:#x} bufhead={head:#010x} hsize={hsize:#x} hpos={hpos:#x}")
}

unsafe fn mapping_state(base: usize, handle: usize) -> String {
    if handle < 0x10000 {
        return "handle=0".to_string();
    }
    let tab = core::ptr::read_unaligned((handle + 0x20) as *const usize);
    let n = core::ptr::read_unaligned((handle + 0x28) as *const u32);
    let f30 = core::ptr::read_unaligned((handle + 0x30) as *const usize);
    let f38 = core::ptr::read_unaligned((handle + 0x38) as *const usize);
    let mut s = format!("maptab={tab:#x} mapn={n} f30={f30:#x} f38={f38:#x}");
    if tab >= 0x10000 && n < 0x10000 {
        for i in 0..(n as usize).min(3) {
            let d = core::ptr::read_unaligned((tab + i * 8) as *const u64);
            s.push_str(&format!(" d{i}={d:#x}"));
        }
        if n > 3 {
            let d = core::ptr::read_unaligned((tab + (n as usize - 1) * 8) as *const u64);
            s.push_str(&format!(" dlast={d:#x}"));
        }
    }
    let get: unsafe extern "system" fn() -> *mut u8 = core::mem::transmute(base + 0x4f8eca0);
    let t = get();
    let mgr = if t.is_null() { 0 } else { core::ptr::read_unaligned(t.add(0x10) as *const usize) };
    let mgr_vt = if mgr < 0x10000 { 0 } else { core::ptr::read_unaligned(mgr as *const usize) };
    let slot = if mgr_vt < 0x10000 { 0 } else { core::ptr::read_unaligned((mgr_vt + 0x228) as *const usize) };
    s.push_str(&format!(" mgr={mgr:#x} mgr_vt={} slot228={}", module_of(base, mgr_vt), module_of(base, slot)));
    s
}

unsafe extern "system" fn attach_probe(reader: *mut u8, buf: *mut u8, size: u32, ret: u32) {
    static N: AtomicUsize = AtomicUsize::new(0);
    if N.fetch_add(1, Ordering::Relaxed) >= 8 {
        return;
    }
    let base = EXE_BASE.load(Ordering::Acquire);
    let vt = if base == 0 { 0 } else { core::ptr::read_unaligned((base + STORAGE_SINGLETON) as *const usize) };
    let slot = if vt < 0x10000 { 0 } else { core::ptr::read_unaligned((vt + 0x60) as *const usize) };
    let api = if base == 0 { [0usize; 3] } else {
        [
            core::ptr::read_unaligned((base + 0x6793970) as *const usize),
            core::ptr::read_unaligned((base + 0x6793978) as *const usize),
            core::ptr::read_unaligned((base + 0x67939c0) as *const usize),
        ]
    };
    let handle = if reader.is_null() { 0 } else { core::ptr::read_unaligned(reader.add(0x08) as *const usize) };
    crate::record_raw(MODULE, "platform.view", &format!("attach buf={buf:p} size={size:#x} ret={ret:#x} {} storage_vt={} slot60={} api=[{} {} {}] {}", reader_state(reader), module_of(base, vt), module_of(base, slot), module_of(base, api[0]), module_of(base, api[1]), module_of(base, api[2]), mapping_state(base, handle)));
}

unsafe extern "system" fn magic_probe(reader: *mut u8, magic: *mut u8, _size: u32, ret: u32) {
    static N: AtomicUsize = AtomicUsize::new(0);
    if N.fetch_add(1, Ordering::Relaxed) >= 8 {
        return;
    }
    let raw = if magic.is_null() { 0 } else { core::ptr::read_unaligned(magic as *const u32) };
    let bytes = raw.to_le_bytes();
    let text: String = bytes.iter().map(|b| if b.is_ascii_graphic() { *b as char } else { '.' }).collect();
    crate::record_raw(MODULE, "platform.view", &format!("magic ret={ret:#x} raw={raw:#010x} bytes={bytes:02x?} '{text}' {}", reader_state(reader)));
}

unsafe fn hook_probe_call(base: usize, cave: usize, site_off: usize, want_target: usize, ret_off: usize, probe: usize) -> bool {
    let site = base + site_off;
    let bytes = core::ptr::read_unaligned(site as *const [u8; 5]);
    let rel_in = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let target = (site as isize + 5 + rel_in as isize) as usize;
    if bytes[0] != 0xe8 || target != base + want_target {
        crate::record_raw(MODULE, "platform.view", &format!("probe hook skipped: EXE+{site_off:#x} old={bytes:02x?} target={target:#x} (want E8 -> {:#x})", base + want_target));
        return false;
    }
    let mut s = [0u8; PROBE_STUB_LEN];
    s[0] = 0x51;
    s[1] = 0x52;
    s[2] = 0x41;
    s[3] = 0x50;
    s[4] = 0x41;
    s[5] = 0x51;
    s[6..10].copy_from_slice(&[0x48, 0x83, 0xec, 0x20]);
    s[10] = 0x48;
    s[11] = 0xb8;
    s[12..20].copy_from_slice(&((base + want_target) as u64).to_le_bytes());
    s[20] = 0xff;
    s[21] = 0xd0;
    s[22..25].copy_from_slice(&[0x49, 0x89, 0xc1]);
    s[25..30].copy_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
    s[30..35].copy_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x30]);
    s[35..40].copy_from_slice(&[0x4c, 0x8b, 0x44, 0x24, 0x28]);
    s[40] = 0x48;
    s[41] = 0xb8;
    s[42..50].copy_from_slice(&(probe as u64).to_le_bytes());
    s[50] = 0xff;
    s[51] = 0xd0;
    s[52..56].copy_from_slice(&[0x48, 0x83, 0xc4, 0x20]);
    s[56] = 0x41;
    s[57] = 0x59;
    s[58] = 0x41;
    s[59] = 0x58;
    s[60] = 0x5a;
    s[61] = 0x59;
    s[62] = 0xe9;
    let back = ((base + ret_off) as i64) - ((cave as i64) + PROBE_STUB_LEN as i64);
    s[63..67].copy_from_slice(&(back as i32).to_le_bytes());
    core::ptr::copy_nonoverlapping(s.as_ptr(), cave as *mut u8, PROBE_STUB_LEN);
    FlushInstructionCache(GetCurrentProcess(), cave as *const c_void, PROBE_STUB_LEN);
    let mut old_protect = 0u32;
    if VirtualProtect(site as *mut c_void, 5, 0x40, &mut old_protect) == 0 {
        crate::record_raw(MODULE, "platform.view", &format!("probe hook site EXE+{site_off:#x} VirtualProtect failed"));
        return false;
    }
    let mut patch = [0u8; 5];
    patch[0] = 0xe9;
    let rel = ((cave as i64) - ((site as i64) + 5)) as i32;
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    core::ptr::write_unaligned(site as *mut [u8; 5], patch);
    FlushInstructionCache(GetCurrentProcess(), site as *const c_void, 5);
    let mut tmp = 0u32;
    VirtualProtect(site as *mut c_void, 5, old_protect, &mut tmp);
    crate::record_raw(MODULE, "platform.view", &format!("probe hook EXE+{site_off:#x} -> cave {cave:#x} (rel {rel:#x}, orig target EXE+{want_target:#x}, back EXE+{ret_off:#x})"));
    true
}

unsafe fn shift_class(own: *mut u8, n: u32, o: usize, a: u32) -> usize {
    const SHIFTS: [i64; 8] = [0, 0x10000, -0x10000, 0xf0000, -0xf0000, 0x100000, -0x100000, 0x1000];
    for (i, &s) in SHIFTS.iter().enumerate() {
        let p = o as i64 + s;
        if p >= 0 && (p as usize) + 4 <= n as usize && a == core::ptr::read_unaligned(own.add(p as usize) as *const u32) {
            return i;
        }
    }
    usize::MAX
}

const SHIFT_CHARS: [char; 8] = ['.', 'T', 't', 'F', 'f', 'M', 'm', 'k'];

unsafe extern "system" fn read_api_probe(hf: isize, buf: *mut u8, n: u32, got: *mut u32, ov: *mut u8) -> i32 {
    static N: AtomicUsize = AtomicUsize::new(0);
    static BIG: AtomicUsize = AtomicUsize::new(0);
    static HUGE: AtomicUsize = AtomicUsize::new(0);
    let n_calls = N.fetch_add(1, Ordering::Relaxed);
    let orig: unsafe extern "system" fn(isize, *mut u8, u32, *mut u32, *mut u8) -> i32 = core::mem::transmute(ORIG_READ.load(Ordering::Acquire));
    let huge = n >= 0x1000000 && HUGE.fetch_add(1, Ordering::Relaxed) < 4;
    let tally = |b: *mut u8| -> String {
        if b.is_null() {
            return "buf=null".to_string();
        }
        let p = |o: usize| core::ptr::read_unaligned(b.add(o) as *const u32);
        format!("b0={:#010x} b1k={:#010x} bF={:#010x} b1M={:#010x}", p(0), p(0x1000), p(0xf0000), p(0x100000))
    };
    if huge {
        let ovb = if ov.is_null() { [0u8; 32] } else { core::ptr::read_unaligned(ov as *const [u8; 32]) };
        let mut alias = String::new();
        let mut walk = String::new();
        let mut regions = 0u32;
        if !buf.is_null() {
            let (w, rn) = range_walk(buf as usize, buf as usize + n as usize, 20);
            walk = w;
            regions = rn;
            let cands = [0usize, 0x1000, 0x10000, 0xd0000, 0xf0000, 0x1e0000, 0x100000, 0x1f0000, 0x1000000, 0x1010000, 0x10000000, 0x100f0000, 0x2000000, 0x20f0000, 0x20000, 0x200000];
            for (i, &o) in cands.iter().enumerate() {
                if o + 4 <= n as usize {
                    core::ptr::write_unaligned(buf.add(o) as *mut u32, 0xAB00_0000u32 | i as u32);
                }
            }
            for &o in cands.iter() {
                if o + 4 > n as usize {
                    continue;
                }
                let v = core::ptr::read_unaligned(buf.add(o) as *const u32);
                let hit = if v & 0xffff_0000 == 0xAB00_0000 { (v & 0xffff) as i64 } else { -1 };
                alias.push_str(&format!(" [{o:#x}]={hit}"));
            }
        }
        crate::record_raw(MODULE, "platform.read", &format!("bigpre handle={hf:#x} buf={buf:p} n={n:#x} ov={ovb:02x?} before {} regions={regions} walk={walk} alias={alias}", tally(buf)));
    }
    let before = if buf.is_null() { 0 } else { core::ptr::read_unaligned(buf as *const u32) };
    let r = orig(hf, buf, n, got, ov);
    let log = n >= 0x1000000 || (n >= 0x8000 && BIG.fetch_add(1, Ordering::Relaxed) < 160);
    if log {
        let err = GetLastError();
        let gotv = if got.is_null() { 0 } else { core::ptr::read_unaligned(got) };
        let off = if ov.is_null() { 0 } else { core::ptr::read_unaligned(ov.add(0x10) as *const u64) };
        let after = if buf.is_null() { 0 } else { core::ptr::read_unaligned(buf as *const u32) };
        let mut name = [0u16; 260];
        let nlen = GetFinalPathNameByHandleW(hf, name.as_mut_ptr(), 260, 0) as usize;
        let path: String = name.iter().take(nlen.min(260)).map(|c| if *c >= 0x20 && *c < 0x7f { *c as u8 as char } else { '?' }).collect();
        let mut extra = String::new();
        if huge {
            let mut probe_ov = [0u8; 32];
            let mut probe_got = 0u32;
            let mut small = [0u8; 8];
            let r2 = orig(hf, small.as_mut_ptr(), 8, &mut probe_got, probe_ov.as_mut_ptr() as *mut u8);
            extra.push_str(&format!(" smallread@0 ret={r2} got={probe_got:#x} bytes={:02x?} err={:#x}", small, GetLastError()));
            let mut pos: i32 = 0;
            let set = SetFilePointer(hf, 0, &mut pos as *mut i32, 1);
            extra.push_str(&format!(" setfp={set:#x}/{pos:#x} err={:#x}", GetLastError()));
            extra.push_str(&format!(" after {}", tally(buf)));
            let own = VirtualAlloc(core::ptr::null_mut(), n as usize, 0x3000, 0x04) as *mut u8;
            if !own.is_null() {
                let mut own_ov = [0u8; 32];
                let mut own_got = 0u32;
                let r3 = orig(hf, own, n, &mut own_got, own_ov.as_mut_ptr() as *mut u8);
                let mut mism = 0u32;
                let mut first = usize::MAX;
                let mut shift = 0u32;
                let mut back = 0u32;
                let mut samples = 0u32;
                for k in 0..=16usize {
                    let o = k * 0x1000000;
                    if o + 4 > n as usize {
                        break;
                    }
                    let a = core::ptr::read_unaligned(buf.add(o) as *const u32);
                    let b = core::ptr::read_unaligned(own.add(o) as *const u32);
                    samples += 1;
                    if a != b {
                        if first == usize::MAX {
                            first = o;
                        }
                        mism += 1;
                        if o + 0xf0004 <= n as usize && a == core::ptr::read_unaligned(own.add(o + 0xf0000) as *const u32) {
                            shift += 1;
                        }
                        if o >= 0xf0000 && a == core::ptr::read_unaligned(own.add(o - 0xf0000) as *const u32) {
                            back += 1;
                        }
                    }
                }
                let mut page_map = String::new();
                let mut counts = [0u32; 8];
                let mut pm_samples = 0u32;
                for k in 0..64usize {
                    let o = k * 0x10000;
                    if o + 4 > n as usize {
                        break;
                    }
                    let a = core::ptr::read_unaligned(buf.add(o) as *const u32);
                    let c = shift_class(own, n, o, a);
                    if c == usize::MAX {
                        page_map.push('?');
                    } else {
                        counts[c] += 1;
                        page_map.push(SHIFT_CHARS[c]);
                    }
                    pm_samples += 1;
                }
                let mut page_map16 = String::new();
                let mut counts16 = [0u32; 8];
                for k in 0..=17usize {
                    let o = k * 0x1000000;
                    if o + 4 > n as usize {
                        break;
                    }
                    let a = core::ptr::read_unaligned(buf.add(o) as *const u32);
                    let c = shift_class(own, n, o, a);
                    if c == usize::MAX {
                        page_map16.push('?');
                    } else {
                        counts16[c] += 1;
                        page_map16.push(SHIFT_CHARS[c]);
                    }
                }
                let mut firstmm = usize::MAX;
                let mut o = 0usize;
                while o + 4 <= n as usize && o < 0x800000 {
                    if core::ptr::read_unaligned(buf.add(o) as *const u32) != core::ptr::read_unaligned(own.add(o) as *const u32) {
                        firstmm = o;
                        break;
                    }
                    o += 0x1000;
                }
                crate::record_raw(MODULE, "platform.read", &format!("ownbuf={own:p} ret={r3} got={own_got:#x} err={:#x} {} cmp samples={samples} mism={mism} first={first:#x} shiftF={shift} backF={back} firstmm={firstmm:#x} pm4M={page_map}/{pm_samples} counts={counts:?} pm16M={page_map16} counts16={counts16:?}", GetLastError(), tally(own)));
                VirtualFree(own as *mut c_void, 0, 0x8000);
            }
        }
        crate::record_raw(MODULE, "platform.read", &format!("read #{} handle={hf:#x} type={:#x} path='{path}' buf={buf:p} n={n:#x} off={off:#x} -> ret={r} err={err} got={gotv:#x} head {before:#010x} -> {after:#010x}{extra}", n_calls + 1, GetFileType(hf)));
    }
    r
}

unsafe fn hook_read_api(base: usize) -> bool {
    let slot = base + READ_API_SLOT;
    let cur = core::ptr::read_unaligned(slot as *const usize);
    if cur == 0 {
        crate::record_raw(MODULE, "platform.read", "read api slot null; not hooked");
        return false;
    }
    if cur >= base && cur < base + image_size(base) {
        crate::record_raw(MODULE, "platform.read", &format!("read api slot EXE+{:#x} unresolved; not hooked", cur - base));
        return false;
    }
    ORIG_READ.store(cur, Ordering::Release);
    let head = core::ptr::read_unaligned(cur as *const [u8; 16]);
    let mut old_protect = 0u32;
    if VirtualProtect(slot as *mut c_void, 8, 0x04, &mut old_protect) == 0 {
        crate::record_raw(MODULE, "platform.read", &format!("read api slot VirtualProtect failed (old {cur:#x})"));
        return false;
    }
    core::ptr::write_unaligned(slot as *mut usize, read_api_probe as *const () as usize);
    let mut tmp = 0u32;
    VirtualProtect(slot as *mut c_void, 8, old_protect, &mut tmp);
    crate::record_raw(MODULE, "platform.read", &format!("read api slot EXE+{READ_API_SLOT:#x} old={} ({cur:#x}) code={head:02x?} -> hook", module_of(base, cur)));
    true
}

unsafe fn install_probes(base: usize) {
    if let Some(c) = alloc_cave(base, base + ATTACH_CALL_SITE) {
        hook_probe_call(base, c, ATTACH_CALL_SITE, ATTACH_TARGET, ATTACH_RETURN, attach_probe as *const () as usize);
    }
    if let Some(c) = alloc_cave(base, base + MAGIC_CALL_SITE) {
        hook_probe_call(base, c, MAGIC_CALL_SITE, MAGIC_TARGET, MAGIC_RETURN, magic_probe as *const () as usize);
    }
    hook_read_api(base);
}

unsafe fn install_once() {
    let base = GetModuleHandleW(core::ptr::null()) as usize;
    if base == 0 {
        crate::record_raw(MODULE, "platform.install", "EXE base unavailable; platform:/ device not mapped");
        return;
    }
    let target = base + GET_DEVICE;
    let want = [0xe9u8, 0x0b, 0x00, 0x00, 0x00];
    let got = core::ptr::read_unaligned(target as *const [u8; 5]);
    if got != want {
        crate::record_raw(MODULE, "platform.install", &format!("EXE+{GET_DEVICE:#x} bytes={got:02x?} (want {want:02x?}); platform:/ device not mapped"));
        return;
    }
    let Some(root) = root_path() else {
        crate::record_raw(MODULE, "platform.install", "no title root for platform_root; platform:/ device not mapped");
        return;
    };
    let Some(cave) = alloc_cave(base, target) else {
        crate::record_raw(MODULE, "platform.install", "no code cave within rel32 of EXE+0x968480; platform:/ device not mapped");
        return;
    };
    EXE_BASE.store(base, Ordering::Release);
    CAVE_FLAG.store(cave + STUB_FLAG, Ordering::Release);
    let body = base + GET_DEVICE_BODY;
    let stub = build_stub(cave, body, probe as *const () as usize);
    core::ptr::copy_nonoverlapping(stub.as_ptr(), cave as *mut u8, STUB_LEN);
    FlushInstructionCache(GetCurrentProcess(), cave as *const c_void, STUB_LEN);
    let mut old_protect = 0u32;
    if VirtualProtect(target as *mut c_void, 5, 0x40, &mut old_protect) == 0 {
        crate::record_raw(MODULE, "platform.install", &format!("EXE+{GET_DEVICE:#x} VirtualProtect failed (cave {cave:#x}); platform:/ device not mapped"));
        return;
    }
    let rel = ((cave as i64) - ((target as i64) + 5)) as i32;
    let mut patch = [0u8; 5];
    patch[0] = 0xe9;
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    core::ptr::write_unaligned(target as *mut [u8; 5], patch);
    FlushInstructionCache(GetCurrentProcess(), target as *const c_void, 5);
    let mut tmp = 0u32;
    VirtualProtect(target as *mut c_void, 5, old_protect, &mut tmp);
    let patched = core::ptr::read_unaligned(target as *const [u8; 5]);
    crate::record_raw(MODULE, "platform.install", &format!("GetDevice hook EXE+{GET_DEVICE:#x} -> cave {cave:#x} (rel {rel:#x}, body {body:#x}); platform root '{root}'; patch={patched:02x?} protect {old_protect:#x} restored"));
    if let Some(view_cave) = alloc_cave(base, base + VIEW_CALL_SITE) {
        hook_view_call_site(base, view_cave);
    }
    if super::setting("map_platform_probe").as_deref() == Some("1") {
        install_probes(base);
    }
}

unsafe fn is_platform(name: *const u8) -> bool {
    let mut i = 0;
    while i < PREFIX.len() {
        let c = *name.add(i);
        if c == 0 {
            return false;
        }
        if c.to_ascii_lowercase() != PREFIX[i] {
            return false;
        }
        i += 1;
    }
    true
}

unsafe fn callers(base: usize) -> String {
    let mut frames = [core::ptr::null_mut::<c_void>(); 5];
    let n = RtlCaptureStackBackTrace(2, 5, frames.as_mut_ptr(), core::ptr::null_mut()) as usize;
    let mut s = String::new();
    for f in frames.iter().take(n) {
        let a = *f as usize;
        if a >= base && a < base + 0x2000000 {
            s.push_str(&format!(" EXE+{:#x}", a - base));
        } else {
            s.push_str(&format!(" {a:#x}"));
        }
    }
    s
}

unsafe extern "system" fn open_hook(this: *mut u8, path: *const u8, flag: u32) -> usize {
    let orig: unsafe extern "system" fn(*mut u8, *const u8, u32) -> usize = core::mem::transmute(ORIG_OPEN.load(Ordering::Acquire));
    let n = OPEN_N.fetch_add(1, Ordering::Relaxed);
    if n >= 32 || path.is_null() {
        return orig(this, path, flag);
    }
    let name = super::cstr(path).unwrap_or_default();
    let trace = callers(EXE_BASE.load(Ordering::Acquire));
    let r = orig(this, path, flag);
    crate::record_raw(MODULE, "platform.open", &format!("#{} flag={flag} path={name} -> {r:#x} callers:{trace}", n + 1));
    r
}

unsafe fn spy_vtable(obj: *mut u8) -> Option<usize> {
    let vt = core::ptr::read_unaligned(obj as *const usize);
    if vt == 0 {
        return None;
    }
    let mut copy = vec![0usize; 0x80];
    core::ptr::copy_nonoverlapping(vt as *const usize, copy.as_mut_ptr(), 0x80);
    let mut copy = copy.into_boxed_slice();
    let mut hooked = 0usize;
    if copy[4] == open_hook as *const () as usize {
        return None;
    }
    ORIG_OPEN.store(copy[4], Ordering::Release);
    copy[4] = open_hook as *const () as usize;
    hooked += 1;
    if chunked_read() {
        let read_slot = core::ptr::read_unaligned((vt + DEV_READ_SLOT_INDEX * 8) as *const usize);
        if read_slot >= 0x10000 {
            ORIG_DEV_READ.store(read_slot, Ordering::Release);
            copy[DEV_READ_SLOT_INDEX] = dev_read_hook as *const () as usize;
            hooked += 1;
        }
    }
    let p = Box::leak(copy).as_mut_ptr();
    core::ptr::write_unaligned(obj as *mut usize, p as usize);
    crate::record_raw(MODULE, "platform.device", &format!("vtable spy hooked {hooked} slot(s): open={} read={}", ORIG_OPEN.load(Ordering::Acquire) >= 0x10000, ORIG_DEV_READ.load(Ordering::Acquire)));
    Some(p as usize)
}

fn chunked_read() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::setting("platform_read_chunk").as_deref() == Some("1"))
}

unsafe extern "system" fn dev_read_hook(this: *mut u8, handle: usize, buf: *mut u8, size: u32) -> u32 {
    let orig_addr = ORIG_DEV_READ.load(Ordering::Acquire);
    if orig_addr == 0 {
        return 0;
    }
    let orig: unsafe extern "system" fn(*mut u8, usize, *mut u8, u32) -> u32 = core::mem::transmute(orig_addr);
    if size as usize <= READ_CHUNK || buf.is_null() {
        return orig(this, handle, buf, size);
    }
    let tmp = VirtualAlloc(core::ptr::null_mut(), READ_CHUNK, 0x3000, 0x04) as *mut u8;
    if tmp.is_null() {
        crate::record_raw(MODULE, "platform.device", &format!("chunked read: no {READ_CHUNK:#x} temp buffer for {size:#x}"));
        return orig(this, handle, buf, size);
    }
    let total = size as usize;
    let mut done = 0usize;
    while done < total {
        let n = (total - done).min(READ_CHUNK);
        let r = orig(this, handle, tmp, n as u32) as usize;
        if r == 0 {
            break;
        }
        let take = r.min(n);
        core::ptr::copy_nonoverlapping(tmp, buf.add(done), take);
        done += take;
        if r < n {
            break;
        }
    }
    VirtualFree(tmp as *mut c_void, 0, 0x8000);
    crate::record_raw(MODULE, "platform.device", &format!("chunked read size={size:#x} delivered={done:#x} ({READ_CHUNK:#x} chunks)"));
    done as u32
}

unsafe fn log_alt_name(base: usize) {
    let p = (base + 0x760aff0) as *const u8;
    let bytes = core::ptr::read_unaligned(p as *const [u8; 16]);
    let text: String = bytes.iter().take_while(|b| **b != 0).map(|b| *b as char).collect();
    crate::record_raw(MODULE, "platform.name", &format!("selected shader DB name [EXE+0x760aff0]={bytes:02x?} '{text}'"));
}

unsafe fn register_device(base: usize) -> Result<String, String> {
    if base == 0 {
        return Err("EXE base unavailable".into());
    }
    let root = root_path().ok_or_else(|| "no platform root (title dir unknown)".to_string())?;
    let init_local: unsafe extern "system" fn() = core::mem::transmute(base + LOCAL_DEVICE_INIT);
    init_local();
    let parent = base + LOCAL_DEVICE;
    let parent_vtbl = core::ptr::read_unaligned(parent as *const usize);
    if parent_vtbl == 0 {
        return Err(format!("local device not initialized (EXE+{LOCAL_DEVICE:#x} vtable null)"));
    }
    let alloc: unsafe extern "system" fn(usize) -> *mut u8 = core::mem::transmute(base + TITLE_ALLOC);
    let obj = alloc(DEVICE_SIZE);
    if obj.is_null() {
        return Err("title allocator returned null for 0x118 bytes".into());
    }
    let ctor: unsafe extern "system" fn(*mut u8) = core::mem::transmute(base + RELATIVE_CTOR);
    ctor(obj);
    core::ptr::write_unaligned(obj.add(PARENT_OFF) as *mut usize, parent);
    let bytes = root.as_bytes();
    let n = bytes.len().min(PATH_MAX - 1);
    core::ptr::copy_nonoverlapping(bytes.as_ptr(), obj.add(PATH_OFF), n);
    core::ptr::write_unaligned(obj.add(PATH_OFF + n), 0u8);
    core::ptr::write_unaligned(obj.add(FLAG_OFF), 1u8);
    let spy = spy_vtable(obj);
    let register: unsafe extern "system" fn(*mut u8, *const u8) -> u8 = core::mem::transmute(base + REGISTER);
    if register(obj, NAME.as_ptr()) == 0 {
        return Err(format!("register platform:/ returned false (obj={obj:p} parent={parent:#x} vtbl={parent_vtbl:#x})"));
    }
    log_alt_name(base);
    let prefix_len = core::ptr::read_unaligned(obj.add(PREFIX_LEN_OFF) as *const i32);
    Ok(format!("registered platform:/ -> {root} parent={parent:#x} (vtbl {parent_vtbl:#x}) obj={obj:p} prefix_len={prefix_len} spy={spy:?}"))
}

unsafe fn register() {
    if STATE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    let started = std::time::Instant::now();
    match register_device(EXE_BASE.load(Ordering::Acquire)) {
        Ok(detail) => {
            STATE.store(2, Ordering::Release);
            let flag = CAVE_FLAG.load(Ordering::Acquire);
            if flag != 0 {
                core::ptr::write_unaligned(flag as *mut u8, 1u8);
            }
            crate::record_raw(MODULE, "platform.device", &format!("{detail} in {:.2} ms", started.elapsed().as_secs_f64() * 1000.0));
        }
        Err(e) => {
            STATE.store(0, Ordering::Release);
            if ATTEMPTS.fetch_add(1, Ordering::Relaxed) < 4 {
                crate::record_raw(MODULE, "platform.device", &format!("platform:/ registration failed: {e}"));
            }
        }
    }
}

unsafe extern "system" fn probe(name: *const u8, _flag: u32) {
    if name.is_null() || !is_platform(name) {
        return;
    }
    let n = GETDEV_N.fetch_add(1, Ordering::Relaxed);
    if n < 32 {
        let text = super::cstr(name).unwrap_or_default();
        let trace = callers(EXE_BASE.load(Ordering::Acquire));
        crate::record_raw(MODULE, "platform.getdevice", &format!("#{} {text} callers:{trace}", n + 1));
    }
    if STATE.load(Ordering::Acquire) != 2 {
        register();
    }
}
