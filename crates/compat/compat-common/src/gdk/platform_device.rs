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
const NAME: &[u8] = b"platform:/\0";
const PREFIX: &[u8] = b"platform:";
const MODULE: &str = "xmem";

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetCurrentProcess() -> *mut c_void;
    fn VirtualAlloc(addr: *mut c_void, size: usize, typ: u32, protect: u32) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
    fn FlushInstructionCache(proc: *mut c_void, addr: *const c_void, size: usize) -> i32;
    fn RtlCaptureStackBackTrace(frames_to_skip: u32, frames_to_capture: u32, back_trace: *mut *mut c_void, hash: *mut u32) -> u16;
}

static EXE_BASE: AtomicUsize = AtomicUsize::new(0);
static CAVE_FLAG: AtomicUsize = AtomicUsize::new(0);
static STATE: AtomicU8 = AtomicU8::new(0);
static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
static GETDEV_N: AtomicUsize = AtomicUsize::new(0);
static OPEN_N: AtomicUsize = AtomicUsize::new(0);
static ORIG_OPEN: AtomicUsize = AtomicUsize::new(0);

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
    if copy[4] == open_hook as *const () as usize {
        return None;
    }
    ORIG_OPEN.store(copy[4], Ordering::Release);
    copy[4] = open_hook as *const () as usize;
    let p = Box::leak(copy).as_mut_ptr();
    core::ptr::write_unaligned(obj as *mut usize, p as usize);
    Some(p as usize)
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
