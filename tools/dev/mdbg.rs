// Minimal Windows debug-loop tracer: launches a target under DEBUG_ONLY_THIS_PROCESS,
// captures OutputDebugString output (UE routes its log here), first-chance
// exceptions with module attribution, and the final exit code.
#![allow(non_snake_case, non_camel_case_types)]
use std::ffi::c_void;
use std::collections::BTreeMap;

#[path = "mdbg_heap.rs"]
mod heap;

fn ods_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

type HANDLE = isize;

#[repr(C)]
struct PROCESS_INFORMATION { hProcess: HANDLE, hThread: HANDLE, dwProcessId: u32, dwThreadId: u32 }

#[repr(C)]
struct STARTUPINFOW {
    cb: u32, lpReserved: *mut u16, lpDesktop: *mut u16, lpTitle: *mut u16,
    dwX: u32, dwY: u32, dwXSize: u32, dwYSize: u32, dwXCountChars: u32, dwYCountChars: u32,
    dwFillAttribute: u32, dwFlags: u32, wShowWindow: u16, cbReserved2: u16,
    lpReserved2: *mut u8, hStdInput: HANDLE, hStdOutput: HANDLE, hStdError: HANDLE,
}

#[repr(C)]
struct DEBUG_EVENT { code: u32, pid: u32, tid: u32, _pad: u32, u: [u8; 184] }

extern "system" {
    fn CreateProcessW(app: *const u16, cmd: *mut u16, pa: *mut c_void, ta: *mut c_void,
        inherit: i32, flags: u32, env: *mut c_void, cwd: *const u16,
        si: *const STARTUPINFOW, pi: *mut PROCESS_INFORMATION) -> i32;
    fn WaitForDebugEventEx(evt: *mut DEBUG_EVENT, ms: u32) -> i32;
    fn ContinueDebugEvent(pid: u32, tid: u32, status: u32) -> i32;
    fn ReadProcessMemory(h: HANDLE, addr: *const c_void, buf: *mut u8, n: usize, read: *mut usize) -> i32;
    fn WriteProcessMemory(h: HANDLE, addr: *mut c_void, buf: *const u8, n: usize, wr: *mut usize) -> i32;
    fn TerminateProcess(h: HANDLE, code: u32) -> i32;
    fn GetFinalPathNameByHandleW(h: HANDLE, buf: *mut u16, n: u32, flags: u32) -> u32;
    fn GetModuleHandleW(name: *const u16) -> HANDLE;
    fn GetProcAddress(h: HANDLE, name: *const u8) -> *mut c_void;
    fn OpenThread(access: u32, inherit: i32, tid: u32) -> HANDLE;
    fn SuspendThread(h: HANDLE) -> u32;
    fn ResumeThread(h: HANDLE) -> u32;
    fn GetThreadContext(h: HANDLE, ctx: *mut u8) -> i32;
    fn SetThreadContext(h: HANDLE, ctx: *const u8) -> i32;
    fn CloseHandle(h: HANDLE) -> i32;
    fn GetLastError() -> u32;
    fn Sleep(ms: u32);
}

#[repr(C, align(16))]
struct Ctx([u8; 1256]);

const DEBUG_ONLY_THIS_PROCESS: u32 = 0x2;
const DBG_CONTINUE: u32 = 0x0001_0002;
const DBG_EXCEPTION_NOT_HANDLED: u32 = 0x8001_0001;

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() }

struct ExeBp { rva: u64, addr: u64, orig: u8, planted: bool, replant: bool, hits: u64 }

fn parse_rva(s: &str) -> Option<u64> {
    let t = s.trim();
    if t.is_empty() { return None; }
    let t = t.trim_start_matches("0x").trim_start_matches("0X");
    u64::from_str_radix(t, 16).ok()
}

fn exebp_add_rva(v: &mut Vec<u64>, s: &str) {
    let Some(rva) = parse_rva(s) else { return; };
    if rva == 0 || v.contains(&rva) { return; }
    if v.len() >= 8 { eprintln!("[trace] more than 8 --exebp/--exebplist addresses; ignoring 0x{rva:x}"); return; }
    v.push(rva);
}

fn unplant_all(hproc: HANDLE, bps: &mut [ExeBp]) {
    for bp in bps.iter_mut() {
        if bp.planted {
            let ob = [bp.orig];
            let mut wr = 0usize;
            unsafe { WriteProcessMemory(hproc, bp.addr as *mut c_void, ob.as_ptr(), 1, &mut wr); }
        }
        bp.planted = false;
        bp.replant = false;
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let exe = &args[1];
    let exe_name = exe.rsplit(['\\','/']).next().unwrap().to_string();
    // Optional: --exebp <rva_hex> (repeatable, up to 8) or --exebplist <rva,...>
    // plants breakpoints at exe_base+rva. Alone it dumps registers on hit and
    // terminates; with --trace each hit logs and continues.
    let mut exebp_rvas: Vec<u64> = Vec::new();
    let mut trace_mode = false; // --trace: exebp logs regs+caller and CONTINUES (log-and-continue)
    let mut trace_limit: u64 = std::env::var("MDBG_TRACE_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
    let mut rest: Vec<String> = Vec::new();
    let mut it = args[2..].iter();
    while let Some(a) = it.next() {
        if a == "--exebp" {
            if let Some(v) = it.next() { exebp_add_rva(&mut exebp_rvas, v); }
        } else if a == "--exebplist" {
            if let Some(v) = it.next() {
                for part in v.split([',', ';', ' ']) { exebp_add_rva(&mut exebp_rvas, part); }
            }
        } else if a == "--trace" {
            trace_mode = true;
        } else if a == "--tracelimit" {
            if let Some(v) = it.next() { trace_limit = v.parse().unwrap_or(trace_limit); }
        } else { rest.push(a.clone()); }
    }
    let extra: String = rest.iter().map(|a| match a.split_once('=') {
        Some((k, v)) if v.contains(' ') && !v.starts_with('"') => format!("{k}=\"{v}\""),
        _ if a.contains(' ') && !a.starts_with('"') => format!("\"{a}\""),
        _ => a.clone(),
    }).collect::<Vec<_>>().join(" ");
    let dir = std::path::Path::new(exe).parent().unwrap().to_string_lossy().to_string();
    let cmdline = format!("\"{exe}\" {extra}");
    eprintln!("[trace] launching: {cmdline}\n[trace] cwd: {dir}");

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let mut cmd_w = wide(&cmdline);
    let dir_w = wide(&dir);
    let ok = unsafe {
        CreateProcessW(std::ptr::null(), cmd_w.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut(),
            0, DEBUG_ONLY_THIS_PROCESS, std::ptr::null_mut(), dir_w.as_ptr(), &si, &mut pi)
    };
    if ok == 0 { eprintln!("[trace] CreateProcessW failed err={}", unsafe { GetLastError() }); std::process::exit(1); }
    let hproc = pi.hProcess;

    let mut modules: BTreeMap<u64, String> = BTreeMap::new();
    let start = std::time::Instant::now();
    // Run-time limit in seconds (env MDBG_LIMIT, default 70).
    let limit = std::time::Duration::from_secs(std::env::var("MDBG_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(70));
    let break_stop = std::env::var("MDBG_STOP_ON_BREAK").ok().as_deref() == Some("1");
    let mask_debug = std::env::var("MDBG_MASK_DEBUG").ok().as_deref() == Some("1");
    let dump_crash_on = std::env::var("MDBG_DUMP_CRASH").ok().as_deref() == Some("1");
    let fav_on = std::env::var("MDBG_FIRST_AV").ok().as_deref() == Some("1");
    let av_reg = std::env::var("MDBG_AV_REG").ok().as_deref() == Some("1");
    let hit_sleep_ms = std::env::var("MDBG_HIT_SLEEP_MS").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let hit_rsleep_ms = std::env::var("MDBG_HIT_RSLEEP_MS").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let hit_mgr = std::env::var("MDBG_HIT_MGR").ok().as_deref() == Some("1");
    let watch_b = std::env::var("MDBG_WATCH_B").ok().as_deref() == Some("1");
    let watch_b_at = std::env::var("MDBG_WATCH_B_AT_RVA").ok().and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
    let blob_dump_on = std::env::var("MDBG_BLOB_DUMP").ok().as_deref() == Some("1");
    let blob_out = std::env::var("MDBG_BLOB_OUT").ok();
    let dump_instance_on = std::env::var("MDBG_DUMP_INSTANCE").ok().as_deref() == Some("1");
    let hit_name = std::env::var("MDBG_HIT_NAME").ok().as_deref() == Some("1");
    let hit_key = std::env::var("MDBG_HIT_KEY").ok().as_deref() == Some("1");
    let hit_dump = std::env::var("MDBG_HIT_DUMP").ok().as_deref() == Some("1");
    let plan_dump_on = std::env::var("MDBG_PLAN_DUMP").ok().as_deref() == Some("1");
    let mut fav_count = 0u32;
    let mut ods_seen = false;
    let mut exc_count = 0u32;
    let mut gate = ExcGate::default();
    gate.cap = std::env::var("MDBG_EXC_CAP").ok().and_then(|v| v.parse().ok()).unwrap_or(EXC_STRIKE_CAP);
    let mut av_captured = false;
    let exit_code;
    let mut exe_base = 0u64;
    let exe_size = 0x9a0_0000u64; // size_of_image of the Fortnite EXE (approx)

    // Resolve the process-exit sink. ntdll!RtlExitUserProcess sits at the same
    // address in the child as in us (per-boot ASLR), so we can plant a 0xCC
    // breakpoint there to catch "who is exiting" with a stack scan.
    let sink_addr = unsafe {
        let ntdll = GetModuleHandleW(wide("ntdll.dll").as_ptr());
        GetProcAddress(ntdll, b"RtlExitUserProcess\0".as_ptr()) as u64
    };
    let ntdll_base = unsafe { GetModuleHandleW(wide("ntdll.dll").as_ptr()) as u64 };
    // Continuing breakpoint on CreateFileW to log .uproject opens.
    let tracefile = rest.iter().any(|a| a == "--tracefile");
    let cfw_fn = rest.iter().position(|a| a == "--fn").and_then(|i| rest.get(i + 1)).cloned()
        .unwrap_or_else(|| "NtCreateFile".to_string());
    let nt_mode = cfw_fn.starts_with("Nt");
    let cfw_addr = unsafe {
        let dll = if nt_mode { "ntdll.dll" } else { "kernelbase.dll" };
        let m = GetModuleHandleW(wide(dll).as_ptr());
        let mut cn = cfw_fn.clone().into_bytes(); cn.push(0);
        GetProcAddress(m, cn.as_ptr()) as u64
    };
    eprintln!("[trace] file-trace target: {cfw_fn} @0x{cfw_addr:x} nt_mode={nt_mode}");
    let mut cfw_orig = 0u8;
    let mut cfw_replant_pending = false;
    let mut sink_orig = 0u8;
    let mut sink_planted = false;

    // Probe: breakpoint at xgameruntime!UninitializeApiImpl entry (RVA 0x7b8a0).
    // GDK teardown is called from the WinMain/GuardedMain path that decided to
    // quit; a stack walk here (EXE return addresses) reveals that decision path.
    const PROBE_RVA: u64 = 0x7b8a0;
    let mut xgr_base = 0u64;
    let mut probe_addr = 0u64;
    let mut probe_orig = 0u8;
    let mut bps: Vec<ExeBp> = Vec::new();
    let mut exebp_hits: u64 = 0;
    let mut rsleep_until: Option<std::time::Instant> = None;
    let mut rsleep_snapshot = String::new();
    let mut rsleep_fired = false;

    // MDBG_HANGDUMP=<secs>: once, that long after launch, print a stack scan of every thread
    // (for diagnosing stalls: which threads are blocked where).
    let mut hangdump: Vec<u64> = std::env::var("MDBG_HANGDUMP").ok().map(|v| v.split([',', ' ']).filter_map(|x| x.trim().parse::<u64>().ok()).collect()).unwrap_or_default();
    hangdump.sort_unstable();
    hangdump.reverse();
    let mut tids: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    loop {
        if let Some(&s) = hangdump.last() {
            if start.elapsed().as_secs() >= s {
                hangdump.pop();
                eprintln!("[HANG] thread dump at {s}s unix_ms={} ({} threads)", ods_ms(), tids.len());
                for &t in &tids {
                    dump_thread(hproc, t, &modules);
                }
            }
        }
        if start.elapsed() > limit {
            eprintln!("[trace] time limit reached; terminating");
            unsafe { TerminateProcess(hproc, 1); }
            exit_code = None;
            break;
        }
        if let Some(until) = rsleep_until {
            let done = std::time::Instant::now() >= until;
            if hit_mgr && exe_base != 0 {
                let lines = hit_mgr_lines(hproc, exe_base);
                let text = lines.join("\n");
                if done {
                    eprintln!("[RSLEEP] table after sleep");
                    for l in &lines { eprintln!("{l}"); }
                } else if !text.is_empty() && text != rsleep_snapshot {
                    eprintln!("[RSLEEP] table during sleep");
                    for l in &lines { eprintln!("{l}"); }
                    rsleep_snapshot = text;
                }
            }
            if done { rsleep_until = None; }
        }
        let wait_ms = if rsleep_until.is_some() { 50 } else { 1000 };
        let mut evt: DEBUG_EVENT = unsafe { std::mem::zeroed() };
        if unsafe { WaitForDebugEventEx(&mut evt, wait_ms) } == 0 { continue; }
        let mut status = DBG_CONTINUE;
        match evt.code {
            2 | 3 => { tids.insert(evt.tid); }
            4 => { tids.remove(&evt.tid); }
            _ => {}
        }
        match evt.code {
            3 => { // CREATE_PROCESS: hFile(0), hProcess(8), hThread(16), lpBaseOfImage(24)
                let base = rd_u64(&evt.u, 24);
                exe_base = base;
                modules.insert(base, exe_name.clone());
                // Plant a breakpoint at RtlExitUserProcess in the child.
                if sink_addr != 0 && !sink_planted {
                    let mut orig = [0u8; 1];
                    let mut got = 0usize;
                    unsafe { ReadProcessMemory(hproc, sink_addr as *const c_void, orig.as_mut_ptr(), 1, &mut got); }
                    sink_orig = orig[0];
                    let cc = [0xCCu8];
                    let mut wr = 0usize;
                    let ok = unsafe { WriteProcessMemory(hproc, sink_addr as *mut c_void, cc.as_ptr(), 1, &mut wr) };
                    sink_planted = ok != 0 && wr == 1;
                    eprintln!("[trace] exit-sink RtlExitUserProcess @0x{:x} breakpoint planted={}", sink_addr, sink_planted);
                }
                for rva in &exebp_rvas {
                    let addr = base + rva;
                    let mut orig = [0u8; 1]; let mut got = 0usize;
                    unsafe { ReadProcessMemory(hproc, addr as *const c_void, orig.as_mut_ptr(), 1, &mut got); }
                    let cc = [0xCCu8]; let mut wr = 0usize;
                    let ok = unsafe { WriteProcessMemory(hproc, addr as *mut c_void, cc.as_ptr(), 1, &mut wr) };
                    let planted = ok != 0 && wr == 1;
                    eprintln!("[trace] EXE breakpoint @ rva 0x{:x} (0x{:x}) planted={}", rva, addr, planted);
                    bps.push(ExeBp { rva: *rva, addr, orig: orig[0], planted, replant: false, hits: 0 });
                }
                if tracefile && cfw_addr != 0 {
                    let mut orig = [0u8; 1]; let mut got = 0usize;
                    unsafe { ReadProcessMemory(hproc, cfw_addr as *const c_void, orig.as_mut_ptr(), 1, &mut got); }
                    cfw_orig = orig[0];
                    let cc = [0xCCu8]; let mut wr = 0usize;
                    unsafe { WriteProcessMemory(hproc, cfw_addr as *mut c_void, cc.as_ptr(), 1, &mut wr); }
                    eprintln!("[trace] CreateFileW trace bp @0x{:x}", cfw_addr);
                }
                if mask_debug {
                    let mut pbi = [0u8; 48];
                    let q: unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> i32 = unsafe {
                        std::mem::transmute(GetProcAddress(GetModuleHandleW(wide("ntdll.dll").as_ptr()), b"NtQueryInformationProcess\0".as_ptr()))
                    };
                    let mut ret = 0u32;
                    let st = unsafe { q(hproc, 0, pbi.as_mut_ptr() as *mut c_void, 48, &mut ret) };
                    let peb = rd_u64(&pbi, 8);
                    let zero = [0u8];
                    let mut wr = 0usize;
                    let ok = unsafe { WriteProcessMemory(hproc, (peb + 2) as *mut c_void, zero.as_ptr(), 1, &mut wr) };
                    eprintln!("[trace] mask-debug PEB=0x{peb:x} ntstatus=0x{st:x} BeingDebugged=0 write={ok}/{wr}");
                }
            }
            6 => { // LOAD_DLL: hFile(0), lpBaseOfDll(8)
                let hfile = rd_u64(&evt.u, 0) as HANDLE;
                let base = rd_u64(&evt.u, 8);
                let name = dll_name(hfile);
                if name.eq_ignore_ascii_case("xgameruntime.dll") && xgr_base == 0 {
                    xgr_base = base;
                    probe_addr = base + PROBE_RVA;
                    let mut orig = [0u8; 1]; let mut got = 0usize;
                    unsafe { ReadProcessMemory(hproc, probe_addr as *const c_void, orig.as_mut_ptr(), 1, &mut got); }
                    probe_orig = orig[0];
                    let cc = [0xCCu8]; let mut wr = 0usize;
                    let ok = unsafe { WriteProcessMemory(hproc, probe_addr as *mut c_void, cc.as_ptr(), 1, &mut wr) };
                    eprintln!("[trace] xgameruntime.dll @0x{:x}; probe @0x{:x} planted={}", base, probe_addr, ok != 0 && wr == 1);
                }
                modules.insert(base, name);
            }
            8 => { // OUTPUT_DEBUG_STRING: lpDebugStringData(0 u64), fUnicode(8 u16), nLen(10 u16)
                let ptr = rd_u64(&evt.u, 0);
                let unicode = rd_u16(&evt.u, 8);
                let n = rd_u16(&evt.u, 10) as usize;
                if ptr != 0 && n > 0 && n < 65536 {
                    let mut buf = vec![0u8; n];
                    let mut got = 0usize;
                    unsafe { ReadProcessMemory(hproc, ptr as *const c_void, buf.as_mut_ptr(), n, &mut got); }
                    let s = if unicode != 0 {
                        let u16s: Vec<u16> = buf[..got].chunks_exact(2).map(|c| u16::from_le_bytes([c[0],c[1]])).collect();
                        String::from_utf16_lossy(&u16s)
                    } else { String::from_utf8_lossy(&buf[..got]).into_owned() };
                    // The debug string includes its NUL terminator (and usually a newline).
                    let s = s.replace('\0', "");
                    ods_seen = true;
                    println!("[ODS] {} {}", ods_ms(), s.trim_end_matches(['\n', '\r']));
                    heap::on_ods(hproc, evt.tid, exe_base, tids.len(), &s, &modules);
                }
            }
            1 => { // EXCEPTION. Record: code@0, addr@16, NumParams@24, Info[0]@32, Info[1]@40, firstChance@152
                let ecode = rd_u32(&evt.u, 0);
                let addr = rd_u64(&evt.u, 16);
                let first = rd_u32(&evt.u, 152);
                if ecode == 0x80000003 && tracefile && addr == cfw_addr {
                    cfw_handle(hproc, evt.tid, cfw_addr, cfw_orig, nt_mode);
                    cfw_replant_pending = true;
                    status = DBG_CONTINUE;
                } else if ecode == 0x80000004 {
                    if watch_b && bwatch_data_bp(hproc, evt.tid, exe_base, &modules) {
                        status = DBG_CONTINUE;
                    } else if cfw_replant_pending {
                        let cc = [0xCCu8]; let mut wr = 0usize;
                        unsafe { WriteProcessMemory(hproc, cfw_addr as *mut c_void, cc.as_ptr(), 1, &mut wr); }
                        cfw_replant_pending = false;
                    }
                    for bp in bps.iter_mut().filter(|b| b.replant) {
                        let cc = [0xCCu8]; let mut wr = 0usize;
                        unsafe { WriteProcessMemory(hproc, bp.addr as *mut c_void, cc.as_ptr(), 1, &mut wr); }
                        bp.replant = false;
                    }
                    status = DBG_CONTINUE;
                } else if ecode == 0x80000003 && bps.iter().any(|b| b.addr == addr) {
                    let idx = bps.iter().position(|b| b.addr == addr).unwrap();
                    bps[idx].hits += 1;
                    exebp_hits += 1;
                    let rva = bps[idx].rva;
                    let bp_n = bps[idx].hits;
                    let bp_addr = bps[idx].addr;
                    let bp_orig = bps[idx].orig;
                    let detail = bp_n <= 40;
                    if trace_mode {
                        // Log-and-continue: compact one-liner with caller + key regs, then
                        // restore the original byte, step over it, and re-plant on the
                        // single-step (via the per-breakpoint replant flags).
                        let ctx = hit_report(hproc, evt.tid, rva, exebp_hits, bp_n, &start, &modules, hit_name, hit_key, hit_dump);
                        if detail {
                            hit_probe(hproc, evt.tid, rva, ctx.as_ref(), exe_base, dump_instance_on, blob_dump_on, blob_out.as_deref(), hit_mgr);
                        }
                        if plan_dump_on && rva == 0x0f9fe30 {
                            if let Some(c) = ctx.as_ref() { dump_plan(hproc, c); }
                        }
                        if watch_b && watch_b_at != 0 && rva == watch_b_at {
                            arm_b_watch(hproc, evt.tid, exe_base);
                        }
                        let mut rsleep_ok = false;
                        if hit_rsleep_ms != 0 && !rsleep_fired && rva == 0x5e50f40 {
                            rsleep_ok = remote_sleep(hproc, evt.tid, bp_addr, bp_orig, hit_rsleep_ms, &modules);
                            if rsleep_ok {
                                rsleep_fired = true;
                                rsleep_snapshot = hit_mgr_lines(hproc, exe_base).join("\n");
                                rsleep_until = Some(std::time::Instant::now() + std::time::Duration::from_millis(hit_rsleep_ms as u64));
                            }
                        }
                        if !rsleep_ok {
                            if hit_sleep_ms != 0 && exebp_hits <= 4 {
                                eprintln!("[HITSLEEP] ms={} hit={}", hit_sleep_ms, exebp_hits);
                                unsafe { Sleep(hit_sleep_ms); }
                                if hit_mgr && rva == 0x5e50f40 && detail {
                                    dump_hit_mgr(hproc, exe_base);
                                }
                            }
                            step_over_bp(hproc, evt.tid, bp_addr, bp_orig);
                            bps[idx].replant = true;
                        }
                        if exebp_hits >= trace_limit {
                            unplant_all(hproc, &mut bps);
                            eprintln!("[EXEBP] hit limit {trace_limit} reached; breakpoints removed, debuggee continues");
                        }
                        status = DBG_CONTINUE;
                    } else {
                        eprintln!("[EXEBP] hit rva 0x{:x}", rva);
                        capture_regs(hproc, evt.tid);
                        if blob_dump_on && rva == 0x247b6c0 {
                            dump_blob(hproc, evt.tid, blob_out.as_deref());
                        }
                        if dump_instance_on && (rva == 0x247c8c0 || rva == 0x247b5f2) {
                            dump_instance(hproc, evt.tid);
                        }
                        eprintln!("[EXEBP] EXE-frame stack:");
                        capture_exit(hproc, evt.tid, exe_base, exe_size, &modules);
                        if watch_b && watch_b_at != 0 && rva == watch_b_at {
                            arm_b_watch(hproc, evt.tid, exe_base);
                        }
                        unsafe { TerminateProcess(hproc, 1); }
                        status = DBG_CONTINUE;
                    }
                } else if ecode == 0x80000003 && probe_addr != 0 && addr == probe_addr {
                    eprintln!("[PROBE] xgameruntime UninitializeApiImpl entered — walking EXE stack");
                    let _ = &xgr_base;
                    capture_exit(hproc, evt.tid, exe_base, exe_size, &modules);
                    unsafe { TerminateProcess(hproc, 1); }
                    status = DBG_CONTINUE;
                } else if ecode == 0x80000003 && addr == sink_addr && sink_planted {
                    eprintln!("[EXIT] RtlExitUserProcess reached — capturing stack");
                    let code = capture_exit(hproc, evt.tid, exe_base, exe_size, &modules);
                    capture_exit_extra(hproc, evt.tid, &modules);
                    unsafe { TerminateProcess(hproc, code.unwrap_or(1)); }
                    status = DBG_CONTINUE;
                } else if ecode == 0x80000003 && first != 0 {
                    let site = module_site(addr, &modules);
                    let loader = !ods_seen && addr >= ntdll_base && addr - ntdll_base < 0x400000;
                    eprintln!("[BRK] site={} tid={} t_ms={}{}", site, evt.tid, start.elapsed().as_millis(), if loader { " loader=1" } else { "" });
                    if break_stop && !loader {
                        capture_regs(hproc, evt.tid);
                        dump_call_target(hproc, evt.tid, &modules);
                        eprintln!("[BRK] stack scan at break:");
                        capture_exit(hproc, evt.tid, exe_base, exe_size, &modules);
                        eprintln!("[BRK] MDBG_STOP_ON_BREAK=1: terminating debuggee at this break");
                        unsafe { TerminateProcess(hproc, ecode); }
                    }
                    status = DBG_CONTINUE;
                } else if ecode == 0x80000003 || ecode == 0x4000001F {
                    status = DBG_CONTINUE; // loader/init breakpoint
                } else if ecode == 0x40010006 || ecode == 0x4001000A {
                    // DBG_PRINTEXCEPTION_C / _WIDE_C: OutputDebugString via RaiseException.
                    // Info[0] = char count (incl NUL), Info[1] = pointer to string.
                    let count = rd_u64(&evt.u, 32) as usize;
                    let ptr = rd_u64(&evt.u, 40);
                    let wide = ecode == 0x4001000A;
                    let bytes = if wide { count.saturating_mul(2) } else { count };
                    if ptr != 0 && bytes > 0 && bytes < 65536 {
                        let mut buf = vec![0u8; bytes];
                        let mut got = 0usize;
                        unsafe { ReadProcessMemory(hproc, ptr as *const c_void, buf.as_mut_ptr(), bytes, &mut got); }
                        let s = if wide {
                            let u: Vec<u16> = buf[..got].chunks_exact(2).map(|c| u16::from_le_bytes([c[0],c[1]])).collect();
                            String::from_utf16_lossy(&u)
                        } else { String::from_utf8_lossy(&buf[..got]).into_owned() };
                        let s = s.trim_end_matches(['\0','\n','\r']);
                        println!("[ODS] {} {s}", ods_ms());
                        heap::on_ods(hproc, evt.tid, exe_base, tids.len(), s, &modules);
                    }
                    status = DBG_CONTINUE;
                } else {
                    exc_count += 1;
                    if fav_on && first != 0 && ecode == 0xC0000005 && fav_count < 12 {
                        fav_count += 1;
                        dump_first_av(hproc, evt.tid, addr, fav_count, exe_base, &modules, av_reg);
                    }
                    let m = module_site(addr, &modules);
                    let nparams = rd_u32(&evt.u, 24) as usize;
                    let info = |k: usize| if k < nparams.min(15) { rd_u64(&evt.u, 32 + 8 * k) } else { 0 };
                    let raised = m.to_ascii_lowercase().starts_with("kernelbase.dll");
                    let caller = if raised { raise_caller(hproc, evt.tid, &modules) } else { None };
                    let cpp = ecode == 0xE06D7363 && nparams >= 4 && info(3) != 0;
                    let ty = if cpp { cpp_type_name(|a, n| read_until_fault(hproc, a, n), info(2), info(3)) } else { None };
                    let thrower = if cpp { modules.get(&info(3)).cloned() } else { None };
                    let site = caller.clone().unwrap_or_else(|| m.clone());
                    let v = gate.note(ecode, addr, first != 0, &site, ty.as_deref().unwrap_or(""));
                    if v.log {
                        let mut extra = String::new();
                        if let Some(c) = &caller { extra.push_str(&format!(" caller={c}")); }
                        if let Some(t) = &thrower { extra.push_str(&format!(" thrower_image={t}")); }
                        if let Some(t) = &ty { extra.push_str(&format!(" type={t}")); }
                        eprintln!("[EXC] code=0x{:08X} addr=0x{:x} ({}) firstChance={} {}{} n={} t_ms={} tid={}",
                            ecode, addr, m, first, exc_name(ecode), extra, v.nth, start.elapsed().as_millis(), evt.tid);
                    } else if v.nth == SITE_LOG_N + 1 {
                        eprintln!("[EXC] code=0x{:08X} site={} type={} repeats; further ones go to the summary only", ecode, site, ty.as_deref().unwrap_or("-"));
                    }
                    if ecode == 0xE06D7363 && v.log {
                        let magic = info(0);
                        let obj = info(1);
                        eprintln!("[EXC] CPP firstChance={} addr=0x{:x} info=[0x{:x},0x{:x},0x{:x},0x{:x}]",
                            first, addr, magic, obj, info(2), info(3));
                        if magic == 0x1993_0520 || magic == 0x1993_0521 || magic == 0x1993_0522 {
                            let mut eh = [0u8; 0x40];
                            let mut got = 0usize;
                            let ok = unsafe { ReadProcessMemory(hproc, obj as *const c_void, eh.as_mut_ptr(), eh.len(), &mut got) };
                            eprintln!("[EXC] EHOBJ 0x{:x} read={ok} bytes={got}", obj);
                            let mut row = 0usize;
                            while row < got.min(0x40) {
                                let end = (row + 16).min(got);
                                let hex: Vec<String> = eh[row..end].iter().map(|b| format!("{b:02x}")).collect();
                                eprintln!("[EHOBJ+0x{:02x}] {}", row, hex.join(" "));
                                row += 16;
                            }
                            for off in [0x8usize, 0x10, 0x18] {
                                if off + 4 <= got {
                                    let val = rd_u32(&eh, off);
                                    if val >> 28 == 8 {
                                        eprintln!("[EHOBJ+0x{:02x}] u32=0x{:08x} possible HRESULT=0x{:08x}", off, val, val);
                                    } else {
                                        eprintln!("[EHOBJ+0x{:02x}] u32=0x{:08x}", off, val);
                                    }
                                }
                            }
                        }
                        eprintln!("[EXC] C++ exception stack scan (BvhBuilder/EXE first 3 each):");
                        exc_stack_frames(hproc, evt.tid, &modules, &exe_name);
                    }
                    if first == 0 && dump_crash_on {
                        dump_crash(hproc, evt.tid, exe_base, ecode, addr, &modules);
                    }
                    if ecode == 0xC0000005 && !av_captured {
                        av_captured = true;
                        let op = rd_u64(&evt.u, 32); // ExceptionInformation[0]: 0=read 1=write 8=exec
                        let fault = rd_u64(&evt.u, 40); // ExceptionInformation[1]: faulting address
                        let opn = match op { 0 => "READ", 1 => "WRITE", 8 => "EXEC", _ => "?" };
                        eprintln!("[EXC] AV {opn} at 0x{:x}", fault);
                        eprintln!("[EXC] registers + deserialized struct at crash:");
                        capture_regs(hproc, evt.tid);
                        // The package-store lambda keeps the deserialized entry at [rbp+0x70].
                        // Dump rbp-relative so we can see the count vs the null array pointer.
                        dump_frame(hproc, evt.tid);
                        eprintln!("[EXC] access-violation stack (EXE frames):");
                        capture_exit(hproc, evt.tid, exe_base, exe_size, &modules);
                    }
                    status = DBG_EXCEPTION_NOT_HANDLED; // let the app's handler run
                    if v.terminate {
                        eprintln!("[trace] too many exceptions, terminating ({} strikes: {} unhandled, rest repeated faults at one address)", gate.strikes, gate.second);
                        unsafe { TerminateProcess(hproc,1);}
                    }
                }
            }
            5 => { // EXIT_PROCESS: dwExitCode(0)
                let code = rd_u32(&evt.u, 0);
                exit_code = Some(code);
                eprintln!("[trace] EXIT_PROCESS code={} (0x{:x})", code as i32, code);
                unsafe { ContinueDebugEvent(evt.pid, evt.tid, DBG_CONTINUE); }
                break;
            }
            _ => {}
        }
        unsafe { ContinueDebugEvent(evt.pid, evt.tid, status); }
    }
    unsafe { CloseHandle(pi.hThread); CloseHandle(pi.hProcess); }
    for l in gate.summary() { eprintln!("{l}"); }
    eprintln!("[trace] done. exceptions={} strikes={} exit={:?}", exc_count, gate.strikes, exit_code);
}

const EXC_STRIKE_CAP: u32 = 400;
const SITE_LOG_N: u32 = 5;

fn informational(code: u32) -> bool {
    code >> 30 == 1 || code & 0x2000_0000 != 0 || code < 0x1_0000
}

struct ExcGate {
    cap: u32,
    strikes: u32,
    second: u32,
    rips: BTreeMap<(u32, u64), u32>,
    sites: BTreeMap<(u32, String, String), (u32, u32)>,
}

impl Default for ExcGate {
    fn default() -> Self {
        Self { cap: EXC_STRIKE_CAP, strikes: 0, second: 0, rips: BTreeMap::new(), sites: BTreeMap::new() }
    }
}

#[derive(Debug, PartialEq)]
struct ExcVerdict { log: bool, nth: u32, strike: bool, terminate: bool }

impl ExcGate {
    fn note(&mut self, code: u32, rip: u64, first_chance: bool, site: &str, ty: &str) -> ExcVerdict {
        let e = self.sites.entry((code, site.to_string(), ty.to_string())).or_insert((0, 0));
        e.0 += 1;
        if !first_chance { e.1 += 1; }
        let nth = e.0;
        let strike = if !first_chance {
            self.second += 1;
            true
        } else if informational(code) {
            false
        } else {
            let r = self.rips.entry((code, rip)).or_insert(0);
            *r += 1;
            *r > 1
        };
        if strike { self.strikes += 1; }
        ExcVerdict { log: nth <= SITE_LOG_N || !first_chance, nth, strike, terminate: strike && self.strikes > self.cap }
    }

    fn summary(&self) -> Vec<String> {
        let mut v: Vec<_> = self.sites.iter().collect();
        v.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
        let total: u32 = v.iter().map(|x| x.1 .0).sum();
        let mut out = vec![format!("[EXC] summary: {} exceptions at {} sites, {} unhandled, {} strikes (cap {})", total, v.len(), self.second, self.strikes, self.cap)];
        for ((code, site, ty), (n, sec)) in v {
            out.push(format!("[EXC]   n={:<5} code=0x{:08X} {} site={} type={}{}", n, code, exc_name(*code), site, if ty.is_empty() { "-" } else { ty }, if *sec > 0 { format!(" unhandled={sec}") } else { String::new() }));
        }
        out
    }
}

fn is_runtime_module(n: &str) -> bool {
    let n = n.to_ascii_lowercase();
    ["ntdll", "kernelbase", "kernel32", "vcruntime", "ucrtbase", "msvcp", "msvcrt", "concrt"].iter().any(|p| n.starts_with(p))
}

fn module_site(addr: u64, modules: &BTreeMap<u64, String>) -> String {
    modules.range(..=addr).next_back().map(|(b, n)| format!("{} +0x{:x}", n, addr - b)).unwrap_or_else(|| "?".into())
}

fn first_caller(stack: &[u8], modules: &BTreeMap<u64, String>) -> Option<String> {
    let mut i = 0;
    while i + 8 <= stack.len() {
        let v = rd_u64(stack, i);
        if let Some((b, n)) = modules.range(..=v).next_back() {
            if v > 0x10000 && v - b < 0x6000000 && v != *b && !is_runtime_module(n) {
                return Some(format!("{} +0x{:x}", n, v - b));
            }
        }
        i += 8;
    }
    None
}

fn raise_caller(hproc: HANDLE, tid: u32, modules: &BTreeMap<u64, String>) -> Option<String> {
    let hthread = unsafe { OpenThread(0x0008 | 0x0040, 0, tid) };
    if hthread == 0 { return None; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    let ok = unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) };
    unsafe { CloseHandle(hthread); }
    if ok == 0 { return None; }
    let rsp = rd_u64(&ctx.0, 0x98);
    first_caller(&read_until_fault(hproc, rsp, 0x1000), modules)
}

fn rd_i32_at(read: &impl Fn(u64, usize) -> Vec<u8>, a: u64) -> Option<i32> {
    let b = read(a, 4);
    if b.len() < 4 { None } else { Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) }
}

fn cpp_type_name(read: impl Fn(u64, usize) -> Vec<u8>, throw_info: u64, image: u64) -> Option<String> {
    if throw_info == 0 { return None; }
    let cta = image.wrapping_add(rd_i32_at(&read, throw_info + 12)? as u32 as u64);
    if rd_i32_at(&read, cta)? < 1 { return None; }
    let ct = image.wrapping_add(rd_i32_at(&read, cta + 4)? as u32 as u64);
    let td = image.wrapping_add(rd_i32_at(&read, ct + 4)? as u32 as u64);
    let raw = read(td + 16, 256);
    let n = raw.iter().position(|&c| c == 0)?;
    let name = String::from_utf8_lossy(&raw[..n]).into_owned();
    if name.is_empty() { None } else { Some(undecorate_type(&name)) }
}

fn undecorate_type(d: &str) -> String {
    let body = d.strip_prefix(".?AV").or_else(|| d.strip_prefix(".?AU")).or_else(|| d.strip_prefix(".?AW4"));
    match body {
        Some(b) if b.ends_with("@@") && !b.contains('?') && !b.contains('$') => {
            let parts: Vec<&str> = b.trim_end_matches('@').split('@').filter(|p| !p.is_empty()).collect();
            parts.iter().rev().cloned().collect::<Vec<_>>().join("::")
        }
        _ => d.to_string(),
    }
}

fn wr_u64(ctx: &mut [u8], o: usize, v: u64) { ctx[o..o+8].copy_from_slice(&v.to_le_bytes()); }
fn wr_u32(ctx: &mut [u8], o: usize, v: u32) { ctx[o..o+4].copy_from_slice(&v.to_le_bytes()); }

/// Handle a CreateFileW breakpoint: log .uproject filenames, then restore the
/// original byte, step back RIP, set the trap flag so we re-plant on the next
/// single-step, and continue.
fn cfw_handle(hproc: HANDLE, tid: u32, cfw_addr: u64, cfw_orig: u8, nt_mode: bool) {
    let hthread = unsafe { OpenThread(0x58, 0, tid) };
    if hthread == 0 { return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 { unsafe { CloseHandle(hthread); } return; }
    // Resolve the filename pointer + length.
    let (strptr, strlen_bytes) = if nt_mode {
        // NtCreateFile: r8 = POBJECT_ATTRIBUTES; +0x10 = PUNICODE_STRING; US{len u16, max u16, buf u64}
        let oa = rd_u64(&ctx.0, 0xB8);
        let us = read_u64(hproc, oa + 0x10).unwrap_or(0);
        if us == 0 { unsafe { CloseHandle(hthread); } return; }
        let lenmax = read_u64(hproc, us).unwrap_or(0);
        let len = (lenmax & 0xffff) as usize;
        let buf = read_u64(hproc, us + 8).unwrap_or(0);
        (buf, len)
    } else {
        (rd_u64(&ctx.0, 0x80), 540usize) // CreateFileW/2: rcx = wchar* (NUL-terminated)
    };
    if strptr > 0x10000 && strlen_bytes >= 4 && strlen_bytes < 2048 {
        let mut buf = vec![0u8; strlen_bytes]; let mut got = 0usize;
        unsafe { ReadProcessMemory(hproc, strptr as *const c_void, buf.as_mut_ptr(), buf.len(), &mut got); }
        let u: Vec<u16> = buf[..got].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
        let s = String::from_utf16_lossy(&u);
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let l = s.to_lowercase();
        let interesting = l.contains(".u") || l.contains("fortnitegame") || l.contains(".ini") || l.contains(".pak");
        if interesting || n < 30 {
            eprintln!("[FILE #{n}] {:?}", s);
        }
    }
    // restore original byte so the instruction executes
    let ob = [cfw_orig]; let mut wr = 0usize;
    unsafe { WriteProcessMemory(hproc, cfw_addr as *mut c_void, ob.as_ptr(), 1, &mut wr); }
    // rip -= 1, set trap flag
    let rip = rd_u64(&ctx.0, 0xF8).wrapping_sub(1);
    wr_u64(&mut ctx.0, 0xF8, rip);
    let eflags = (rd_u64(&ctx.0, 0x44) as u32) | 0x100;
    wr_u32(&mut ctx.0, 0x44, eflags);
    unsafe { SetThreadContext(hthread, ctx.0.as_ptr()); CloseHandle(hthread); }
}

fn step_over_bp(hproc: HANDLE, tid: u32, bp_addr: u64, bp_orig: u8) {
    let hthread = unsafe { OpenThread(0x58, 0, tid) };
    if hthread == 0 { return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        unsafe { CloseHandle(hthread); }
        return;
    }
    let ob = [bp_orig];
    let mut wr = 0usize;
    unsafe { WriteProcessMemory(hproc, bp_addr as *mut c_void, ob.as_ptr(), 1, &mut wr); }
    let rip = rd_u64(&ctx.0, 0xF8).wrapping_sub(1);
    wr_u64(&mut ctx.0, 0xF8, rip);
    let eflags = (rd_u64(&ctx.0, 0x44) as u32) | 0x100;
    wr_u32(&mut ctx.0, 0x44, eflags);
    unsafe { SetThreadContext(hthread, ctx.0.as_ptr()); CloseHandle(hthread); }
}

fn capture_regs(hproc: HANDLE, tid: u32) {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { eprintln!("[EXEBP] OpenThread failed"); return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[EXEBP] GetThreadContext failed"); unsafe { CloseHandle(hthread); } return;
    }
    let g = |o: usize| rd_u64(&ctx.0, o);
    eprintln!("[EXEBP] rax=0x{:x} rbx=0x{:x} rcx=0x{:x} rdx=0x{:x} rsi=0x{:x} rdi=0x{:x} r8=0x{:x} r9=0x{:x}",
        g(0x78), g(0x90), g(0x80), g(0x88), g(0xA8), g(0xB0), g(0xB8), g(0xC0));
    eprintln!("[EXEBP] r14=0x{:x} r15=0x{:x} rbp=0x{:x} rsp=0x{:x}", g(0xD8), g(0xE0), g(0xA0), g(0x98));
    // Dump 64 bytes at r14 (commonly a struct/desc pointer in these call sites).
    for (nm, rv) in [("r14", g(0xD8)), ("rdx", g(0x88)), ("r9", g(0xC0))] {
        if rv > 0x10000 {
            let mut buf = [0u8; 64]; let mut got = 0usize;
            unsafe { ReadProcessMemory(hproc, rv as *const c_void, buf.as_mut_ptr(), 64, &mut got); }
            if got >= 16 {
                let hex: String = buf[..got].chunks(4).map(|c| {
                    let mut v=0u32; for (i,&b) in c.iter().enumerate(){v|=(b as u32)<<(i*8);} format!("{v:08x} ")
                }).collect();
                eprintln!("[EXEBP] [{nm}] = {hex}");
            }
        }
    }
    eprintln!("[EXEBP] eax(32)={} (0x{:08x})", g(0x78) as u32 as i32, g(0x78) as u32);
    // Online-heap struct dump: r9 = FD3D12SubAllocatedOnlineHeap, r8 = computed GPU handle.
    // Layout: [r9+0x1C]=increment [r9+0x20]=blockCPUbase [r9+0x28]=blockGPUbase
    //         [r9+8]=parent, parent+0x4C0=globalCPUbase parent+0x4C8=globalGPUbase
    {
        let r9 = g(0xC0); let r8 = g(0xB8);
        if r9 > 0x10000 {
            let incr = read_u64(hproc, r9 + 0x1C).map(|v| v as u32).unwrap_or(0);
            let cpu_base = read_u64(hproc, r9 + 0x20).unwrap_or(0);
            let gpu_base = read_u64(hproc, r9 + 0x28).unwrap_or(0);
            let parent = read_u64(hproc, r9 + 0x8).unwrap_or(0);
            let g_gpu = read_u64(hproc, parent + 0x4C8).unwrap_or(0);
            let g_cpu = read_u64(hproc, parent + 0x4C0).unwrap_or(0);
            eprintln!("[EXEBP] onlineHeap r9=0x{r9:x}: incr={incr} blockCPU=0x{cpu_base:x} blockGPU=0x{gpu_base:x} | parent=0x{parent:x} gCPU=0x{g_cpu:x} gGPU=0x{g_gpu:x} | HANDLE(r8)=0x{r8:x}");
        }
    }
    // AllocateBlock view: rsi = parent (global heap embedded at +0x490), rcx = new block
    // GPU base, rdi = subheap. Dump the global cached bases.
    {
        let rsi = g(0xA8); let rcx = g(0x80); let rdi = g(0xB0);
        if rsi > 0x10000 {
            let g_cpu = read_u64(hproc, rsi + 0x4C0).unwrap_or(0);
            let g_gpu = read_u64(hproc, rsi + 0x4C8).unwrap_or(0);
            let g_incr = read_u64(hproc, rsi + 0x4B8).map(|v| v as u32).unwrap_or(0);
            // global heap embedded at parent+0x490: its own cached base at +0x38 (0x490+0x38=0x4C8 already)
            eprintln!("[EXEBP/AllocBlock] parent(rsi)=0x{rsi:x} gIncr={g_incr} gCPU=0x{g_cpu:x} gGPU=0x{g_gpu:x} | newBlockGPU(rcx)=0x{rcx:x} subheap(rdi)=0x{rdi:x}");
        }
    }
    // Try interpreting each reg as a raw wchar* (direct NUL-terminated string).
    for (name, rv) in [("rcx", g(0x80)), ("rdx", g(0x88)), ("r8", g(0xB8)), ("r9", g(0xC0)), ("rax", g(0x78))] {
        if rv > 0x10000 {
            let mut buf = vec![0u8; 540];
            let mut got = 0usize;
            unsafe { ReadProcessMemory(hproc, rv as *const c_void, buf.as_mut_ptr(), buf.len(), &mut got); }
            if got >= 4 {
                let u: Vec<u16> = buf[..got].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
                if u.len() >= 3 {
                    let s = String::from_utf16_lossy(&u);
                    if s.chars().all(|c| (' '..='~').contains(&c)) && s.contains(['/', '\\', '.']) {
                        eprintln!("[EXEBP] {name} as wchar*: {:?}", s);
                    }
                }
            }
        }
    }
    // Try interpreting rcx/rdx/rax as an FString& (TArray<wchar>: [ptr][num i32]).
    for (name, rv) in [("rdx", g(0x88)), ("rcx", g(0x80)), ("rax", g(0x78)), ("r8", g(0xB8))] {
        if let Some(dataptr) = read_u64(hproc, rv) {
            if let Some(lenraw) = read_u64(hproc, rv + 8) {
                let num = (lenraw & 0xffff_ffff) as i32;
                if (1..4096).contains(&num) && dataptr > 0x10000 {
                    let bytes = (num as usize) * 2;
                    let mut buf = vec![0u8; bytes];
                    let mut got = 0usize;
                    unsafe { ReadProcessMemory(hproc, dataptr as *const c_void, buf.as_mut_ptr(), bytes, &mut got); }
                    if got >= 2 {
                        let u: Vec<u16> = buf[..got].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                        let s = String::from_utf16_lossy(&u);
                        if s.chars().all(|c| c == '\0' || (' '..='~').contains(&c)) {
                            eprintln!("[EXEBP] {name} as FString (len {num}): {:?}", s.trim_end_matches('\0'));
                        }
                    }
                }
            }
        }
    }
    unsafe { CloseHandle(hthread); }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Mbi {
    base: usize,
    alloc_base: usize,
    alloc_protect: u32,
    partition: u16,
    pad0: u16,
    size: usize,
    state: u32,
    protect: u32,
    kind: u32,
    pad1: u32,
}

fn image_site(hproc: HANDLE, v: u64, modules: &BTreeMap<u64, String>) -> Option<String> {
    if v < 0x10000 {
        return None;
    }
    let mut m = Mbi::default();
    if unsafe { VirtualQueryEx(hproc, v as *const c_void, &mut m, std::mem::size_of::<Mbi>()) } == 0 || m.kind != 0x100_0000 {
        return None;
    }
    modules.range(..=v).next_back().filter(|(b, _)| v - **b < 0x800_0000).map(|(b, n)| format!("{} +0x{:x}", n, v - b))
}

fn dump_crash(hproc: HANDLE, tid: u32, exe_base: u64, code: u32, addr: u64, modules: &BTreeMap<u64, String>) {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { eprintln!("[CRASH] OpenThread failed"); return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[CRASH] GetThreadContext failed"); unsafe { CloseHandle(hthread); } return;
    }
    unsafe { CloseHandle(hthread); }
    let g = |o: usize| rd_u64(&ctx.0, o);
    eprintln!("[CRASH] unhandled code=0x{code:08X} addr=0x{addr:x} ({}), registers:", module_site(addr, modules));
    eprintln!("[CRASH] rax=0x{:x} rbx=0x{:x} rcx=0x{:x} rdx=0x{:x} rsi=0x{:x} rdi=0x{:x} rbp=0x{:x} rsp=0x{:x} rip=0x{:x}",
        g(0x78), g(0x90), g(0x80), g(0x88), g(0xA8), g(0xB0), g(0xA0), g(0x98), g(0xF8));
    eprintln!("[CRASH] r8=0x{:x} r9=0x{:x} r10=0x{:x} r11=0x{:x} r12=0x{:x} r13=0x{:x} r14=0x{:x} r15=0x{:x}",
        g(0xB8), g(0xC0), g(0xC8), g(0xD0), g(0xD8), g(0xE0), g(0xE8), g(0xF0));
    let regs: [(&str, u64); 16] = [
        ("rax", g(0x78)), ("rbx", g(0x90)), ("rcx", g(0x80)), ("rdx", g(0x88)),
        ("rsi", g(0xA8)), ("rdi", g(0xB0)), ("rbp", g(0xA0)), ("rsp", g(0x98)),
        ("r8", g(0xB8)), ("r9", g(0xC0)), ("r10", g(0xC8)), ("r11", g(0xD0)),
        ("r12", g(0xD8)), ("r13", g(0xE0)), ("r14", g(0xE8)), ("r15", g(0xF0)),
    ];
    for (name, v) in regs {
        let mut hits = Vec::new();
        for k in 0..4u64 {
            match read_u64(hproc, v.wrapping_add(k * 8)) {
                Some(q) => {
                    let site = image_site(hproc, q, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
                    hits.push(format!("+0x{:x}=0x{:x}{site}", k * 8, q));
                }
                None => { hits.push(format!("+0x{:x}=<unreadable>", k * 8)); break; }
            }
        }
        let own = image_site(hproc, v, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
        eprintln!("[CRASH] {name}=0x{v:x}{own}: {}", hits.join(" "));
    }
    let globals: [(&str, u64, bool); 4] = [
        ("6CEE308", 0x6CEE308, false),
        ("75DF030", 0x75DF030, false),
        ("A9437AC", 0xA9437AC, true),
        ("8759FF8", 0x8759FF8, false),
    ];
    for (name, rva, dword) in globals {
        let a = exe_base.wrapping_add(rva);
        if dword {
            let mut b = [0u8; 4];
            let mut got = 0usize;
            let ok = unsafe { ReadProcessMemory(hproc, a as *const c_void, b.as_mut_ptr(), 4, &mut got) };
            if ok != 0 && got == 4 {
                eprintln!("[GLOB] {name} (dword) rva=0x{rva:x} va=0x{a:x} = 0x{:x}", rd_u32(&b, 0));
            } else {
                eprintln!("[GLOB] {name} (dword) rva=0x{rva:x} va=0x{a:x} = <unreadable>");
            }
        } else {
            match read_u64(hproc, a) {
                Some(q) => {
                    let site = image_site(hproc, q, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
                    eprintln!("[GLOB] {name} rva=0x{rva:x} va=0x{a:x} = 0x{q:x}{site}");
                }
                None => eprintln!("[GLOB] {name} rva=0x{rva:x} va=0x{a:x} = <unreadable>"),
            }
        }
    }
}

fn fav_u8(hproc: HANDLE, addr: u64) -> Option<u8> {
    let mut b = [0u8; 1]; let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, addr as *const c_void, b.as_mut_ptr(), 1, &mut got) };
    if ok != 0 && got == 1 { Some(b[0]) } else { None }
}

fn fav_u16(hproc: HANDLE, addr: u64) -> Option<u16> {
    let mut b = [0u8; 2]; let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, addr as *const c_void, b.as_mut_ptr(), 2, &mut got) };
    if ok != 0 && got == 2 { Some(u16::from_le_bytes(b)) } else { None }
}

fn fav_u32(hproc: HANDLE, addr: u64) -> Option<u32> {
    let mut b = [0u8; 4]; let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, addr as *const c_void, b.as_mut_ptr(), 4, &mut got) };
    if ok != 0 && got == 4 { Some(u32::from_le_bytes(b)) } else { None }
}

fn fav_ctx(hproc: HANDLE, exe_base: u64, modules: &BTreeMap<u64, String>) {
    let a = |rva: u64| exe_base.wrapping_add(rva);
    let site = |v: u64| image_site(hproc, v, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
    let mut hb = [0u8; 4];
    let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, a(0x6d30fe8) as *const c_void, hb.as_mut_ptr(), 4, &mut got) };
    let handles = if ok != 0 && got == 4 { hb } else { [0xff; 4] };
    eprintln!("[FAV/CTX] handle[4] @exe+0x6d30fe8 = {:02x} {:02x} {:02x} {:02x}", handles[0], handles[1], handles[2], handles[3]);
    let gq = |rva: u64| read_u64(hproc, a(rva)).unwrap_or(0);
    eprintln!("[FAV/CTX] exe+0x9dd6ef0=0x{:x}{} exe+0x9dc6e90=0x{:x}{} exe+0x9dd6f38=0x{:x}{}",
        gq(0x9dd6ef0), site(gq(0x9dd6ef0)), gq(0x9dc6e90), site(gq(0x9dc6e90)), gq(0x9dd6f38), site(gq(0x9dd6f38)));
    let w40 = fav_u16(hproc, a(0x9dd6f40)).unwrap_or(0);
    let w42 = fav_u16(hproc, a(0x9dd6f42)).unwrap_or(0);
    let b3d8 = fav_u8(hproc, a(0xa9583d8)).unwrap_or(0xff);
    eprintln!("[FAV/CTX] struct src exe+0x9dd6f40=0x{:x} exe+0x9dd6f42=0x{:x} exe+0xa9583d8=0x{:x}", w40, w42, b3d8);
    let mut ws = String::new();
    for i in 0..6u64 {
        ws.push_str(&format!(" [{}]=0x{:x}", i, fav_u16(hproc, a(0x9dd6f20 + i * 2)).unwrap_or(0)));
    }
    eprintln!("[FAV/CTX] exe+0x9dd6f20 words:{ws}");
    let mgr = gq(0x9dd6ef0);
    if mgr == 0 { return; }
    let vt = read_u64(hproc, mgr).unwrap_or(0);
    let arr68 = read_u64(hproc, mgr + 0xc68).unwrap_or(0);
    let arr78 = read_u64(hproc, mgr + 0xc78).unwrap_or(0);
    let arr80 = read_u64(hproc, mgr + 0xc80).unwrap_or(0);
    let cnt = fav_u16(hproc, mgr + 0xcf8).unwrap_or(0);
    eprintln!("[FAV/CTX] mgr=0x{mgr:x} vtable=0x{vt:x}{} A(c68)=0x{arr68:x}{} B(c78)=0x{arr78:x}{} C(c80)=0x{arr80:x}{} cnt(cf8)=0x{cnt:x}",
        site(vt), site(arr68), site(arr78), site(arr80));
    if arr80 != 0 {
        let mut s = String::new();
        for i in 0..cnt.min(8) as u64 {
            s.push_str(&format!(" [{}]=0x{:x}", i, fav_u32(hproc, arr80 + i * 4).unwrap_or(0)));
        }
        eprintln!("[FAV/CTX] C keys (cnt {cnt}):{s}");
    }
    if arr68 != 0 {
        let mut s = String::new();
        for i in 0..8u64 {
            s.push_str(&format!(" [{}]=0x{:x}", i, fav_u32(hproc, arr68 + i * 4).unwrap_or(0)));
        }
        eprintln!("[FAV/CTX] A(c68) first 8 dwords:{s}");
    }
    if arr78 != 0 {
        let mut s = String::new();
        for i in 0..8u64 {
            let q = read_u64(hproc, arr78 + i * 8).unwrap_or(0);
            s.push_str(&format!(" [{}]=0x{:x}{}", i, q, site(q)));
        }
        eprintln!("[FAV/CTX] B(c78) first 8 qwords:{s}");
    }
    if arr68 != 0 && arr78 != 0 {
        for i in 0..4usize {
            let h = handles[i] as u64;
            let packed = fav_u32(hproc, arr68.wrapping_add(h * 4)).unwrap_or(0);
            let idx = ((packed >> 15) & 0x1ff) as u64;
            let obj = read_u64(hproc, arr78.wrapping_add(idx * 8)).unwrap_or(0);
            eprintln!("[FAV/CTX] h[{i}]=0x{:x} A[h]=0x{:x} idx=0x{:x} B[idx]=0x{:x}{}", handles[i], packed, idx, obj, site(obj));
        }
    }
}

fn dump_first_av(hproc: HANDLE, tid: u32, addr: u64, n: u32, exe_base: u64, modules: &BTreeMap<u64, String>, av_reg: bool) {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { eprintln!("[FAV] OpenThread failed"); return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[FAV] GetThreadContext failed"); unsafe { CloseHandle(hthread); } return;
    }
    unsafe { CloseHandle(hthread); }
    let g = |o: usize| rd_u64(&ctx.0, o);
    let rip = g(0xF8);
    eprintln!("[FAV] n={n} addr=0x{:x} ({}) tid={} rip=0x{:x} ({})", addr, module_site(addr, modules), tid, rip, module_site(rip, modules));
    eprintln!("[FAV] rax=0x{:x} rbx=0x{:x} rcx=0x{:x} rdx=0x{:x} rsi=0x{:x} rdi=0x{:x} rbp=0x{:x} rsp=0x{:x}",
        g(0x78), g(0x90), g(0x80), g(0x88), g(0xA8), g(0xB0), g(0xA0), g(0x98));
    eprintln!("[FAV] r8=0x{:x} r9=0x{:x} r10=0x{:x} r11=0x{:x} r12=0x{:x} r13=0x{:x} r14=0x{:x} r15=0x{:x}",
        g(0xB8), g(0xC0), g(0xC8), g(0xD0), g(0xD8), g(0xE0), g(0xE8), g(0xF0));
    let rsp = g(0x98);
    let mut st = String::new();
    for k in 0..8u64 {
        match read_u64(hproc, rsp.wrapping_add(k * 8)) {
            Some(q) => {
                let site = image_site(hproc, q, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
                st.push_str(&format!(" +0x{:x}=0x{:x}{site}", k * 8, q));
            }
            None => { st.push_str(&format!(" +0x{:x}=<unreadable>", k * 8)); break; }
        }
    }
    eprintln!("[FAV] [rsp]=0x{rsp:x}:{st}");
    let mut fr = String::new();
    for k in 0..6u64 {
        let a = rsp.wrapping_add(0x98 + k * 8);
        match read_u64(hproc, a) {
            Some(q) => {
                let site = image_site(hproc, q, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
                fr.push_str(&format!(" +0x{:x}=0x{:x}{site}", 0x98 + k * 8, q));
            }
            None => { fr.push_str(&format!(" +0x{:x}=<unreadable>", 0x98 + k * 8)); break; }
        }
    }
    eprintln!("[FAV] frame=0x{:x}:{fr}", rsp.wrapping_add(0x98));
    let regs: [(&str, u64); 13] = [
        ("rcx", g(0x80)), ("rdx", g(0x88)), ("rsi", g(0xA8)), ("rdi", g(0xB0)),
        ("rax", g(0x78)), ("r8", g(0xB8)), ("r9", g(0xC0)), ("r10", g(0xC8)),
        ("r11", g(0xD0)), ("r12", g(0xD8)), ("r13", g(0xE0)), ("r14", g(0xE8)),
        ("r15", g(0xF0)),
    ];
    for (name, v) in regs {
        let mut hits = Vec::new();
        for k in 0..4u64 {
            match read_u64(hproc, v.wrapping_add(k * 8)) {
                Some(q) => {
                    let site = image_site(hproc, q, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
                    hits.push(format!("+0x{:x}=0x{:x}{site}", k * 8, q));
                }
                None => { hits.push(format!("+0x{:x}=<unreadable>", k * 8)); break; }
            }
        }
        let own = image_site(hproc, v, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
        eprintln!("[FAV] {name}=0x{v:x}{own}: {}", hits.join(" "));
    }
    if addr.wrapping_sub(exe_base) == 0xb5a5f8 {
        fav_ctx(hproc, exe_base, modules);
        if av_reg { av_reg_dump(hproc, tid, addr, exe_base, modules); }
    }
}

fn av_ascii(hproc: HANDLE, addr: u64) -> Option<String> {
    if addr < 0x10000 { return None; }
    let mut b = [0u8; 64];
    let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, addr as *const c_void, b.as_mut_ptr(), 64, &mut got) };
    if ok == 0 || got < 3 { return None; }
    let z = b[..got].iter().position(|&c| c == 0).unwrap_or(got);
    if z < 3 { return None; }
    if b[..z].iter().all(|&c| (0x20..0x7f).contains(&c)) {
        Some(String::from_utf8_lossy(&b[..z]).into_owned())
    } else { None }
}

fn av_reg_dump(hproc: HANDLE, tid: u32, addr: u64, exe_base: u64, modules: &BTreeMap<u64, String>) {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { eprintln!("[AVREG] OpenThread failed"); return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[AVREG] GetThreadContext failed");
        unsafe { CloseHandle(hthread); }
        return;
    }
    unsafe { CloseHandle(hthread); }
    let g = |o: usize| rd_u64(&ctx.0, o);
    let site = |v: u64| image_site(hproc, v, modules).map(|s| format!(" [{s}]")).unwrap_or_default();
    let gq = |a: u64| read_u64(hproc, a).unwrap_or(0);
    let rip = g(0xF8);
    let rsp = g(0x98);
    let rax = g(0x78);
    let rcx = g(0x80);
    let rdx = g(0x88);
    let rsi = g(0xA8);
    let rdi = g(0xB0);
    let r8 = g(0xB8);
    let r9 = g(0xC0);
    let r10 = g(0xC8);
    let r11 = g(0xD0);
    eprintln!("[AVREG] tid={tid} exc_addr=0x{addr:x} rip=0x{rip:x}{}", site(rip));
    eprintln!("[AVREG] rax=0x{rax:x}{} rcx=0x{rcx:x} rdx=0x{rdx:x} r8=0x{r8:x} r9=0x{r9:x} r10=0x{r10:x} r11=0x{r11:x} rsi=0x{rsi:x} rdi=0x{rdi:x} rsp=0x{rsp:x}", site(rax));
    let desc = rsi;
    let mut dq = String::new();
    for off in [0u64, 8, 0x10, 0x18] {
        let v = gq(desc.wrapping_add(off));
        dq.push_str(&format!(" +0x{off:x}=0x{v:x}{}", site(v)));
    }
    eprintln!("[AVREG] desc(rsi at fault)=0x{desc:x}:{dq}");
    let mut rq = String::new();
    for off in [0u64, 8, 0x10, 0x18] {
        let v = gq(rcx.wrapping_add(off));
        rq.push_str(&format!(" +0x{off:x}=0x{v:x}{}", site(v)));
    }
    eprintln!("[AVREG] raw rcx=0x{rcx:x}:{rq}");
    let mut dbytes = [0u8; 0x20];
    let mut got = 0usize;
    unsafe { ReadProcessMemory(hproc, desc as *const c_void, dbytes.as_mut_ptr(), 0x20, &mut got); }
    if got == 0x20 {
        let all: Vec<String> = dbytes.iter().map(|b| format!("{b:02x}")).collect();
        let tail: Vec<String> = dbytes[0x14..0x20].iter().map(|b| format!("{b:02x}")).collect();
        eprintln!("[AVREG] desc bytes[0..0x20]={}", all.join(" "));
        eprintln!("[AVREG] desc bytes[+0x14..0x20]={}", tail.join(" "));
    } else {
        eprintln!("[AVREG] desc bytes read got=0x{got:x}");
    }
    let mut rbytes = [0u8; 0x20];
    let mut rgot = 0usize;
    unsafe { ReadProcessMemory(hproc, rcx as *const c_void, rbytes.as_mut_ptr(), 0x20, &mut rgot); }
    if rgot == 0x20 {
        let tail: Vec<String> = rbytes[0x14..0x20].iter().map(|b| format!("{b:02x}")).collect();
        eprintln!("[AVREG] raw rcx bytes[+0x14..0x20]={}", tail.join(" "));
    }
    let f38 = gq(exe_base.wrapping_add(0x9dd6f38));
    let f40 = fav_u16(hproc, exe_base.wrapping_add(0x9dd6f40)).unwrap_or(0);
    let f42 = fav_u16(hproc, exe_base.wrapping_add(0x9dd6f42)).unwrap_or(0);
    let b3d8 = fav_u8(hproc, exe_base.wrapping_add(0xa9583d8)).unwrap_or(0);
    eprintln!("[AVREG] desc src: exe+0x9dd6f38=0x{f38:x}{} exe+0x9dd6f40=0x{f40:x} exe+0x9dd6f42=0x{f42:x} exe+0xa9583d8=0x{b3d8:x}", site(f38));
    let mgr = gq(exe_base.wrapping_add(0x9dd6ef0));
    let mut a_ptr = 0u64;
    let mut b_ptr = 0u64;
    let mut c_ptr = 0u64;
    let mut v_ptr = 0u64;
    let mut hb = [0xffu8; 8];
    let mut hgot = 0usize;
    if mgr == 0 {
        eprintln!("[AVREG] mgr=NULL (exe+0x9dd6ef0)");
    } else {
        a_ptr = gq(mgr.wrapping_add(0xc68));
        b_ptr = gq(mgr.wrapping_add(0xc78));
        c_ptr = gq(mgr.wrapping_add(0xc80));
        v_ptr = gq(mgr.wrapping_add(0xd78));
        let cnt = read_u32(hproc, mgr.wrapping_add(0xcf8)).unwrap_or(0xffff_ffff);
        let cnt_lo = fav_u16(hproc, mgr.wrapping_add(0xcf8)).unwrap_or(0xffff);
        let cnt_hi = fav_u16(hproc, mgr.wrapping_add(0xcfa)).unwrap_or(0xffff);
        eprintln!("[AVREG] mgr=0x{mgr:x} raw[c68]=A=0x{a_ptr:x} raw[c78]=B=0x{b_ptr:x} raw[c80]=C=0x{c_ptr:x} raw[cf8 u32]=0x{cnt:x} (u16 lo=0x{cnt_lo:x} hi=0x{cnt_hi:x}) raw[d78]=V=0x{v_ptr:x}");
        if a_ptr != 0 {
            let mut s = String::new();
            for i in 0..8u64 { s.push_str(&format!(" [{i}]=0x{:x}", read_u32(hproc, a_ptr.wrapping_add(i * 4)).unwrap_or(0))); }
            eprintln!("[AVREG] A(desc)@0x{a_ptr:x} dwords:{s}");
        } else { eprintln!("[AVREG] A(desc) ptr NULL"); }
        if b_ptr != 0 {
            let mut s = String::new();
            for i in 0..8u64 {
                let v = gq(b_ptr.wrapping_add(i * 8));
                s.push_str(&format!(" [{i}]=0x{v:x}{}", site(v)));
            }
            eprintln!("[AVREG] B(obj)@0x{b_ptr:x} qwords:{s}");
        } else { eprintln!("[AVREG] B(obj) ptr NULL"); }
        if c_ptr != 0 {
            let mut s = String::new();
            for i in 0..8u64 { s.push_str(&format!(" [{i}]=0x{:x}", read_u32(hproc, c_ptr.wrapping_add(i * 4)).unwrap_or(0))); }
            eprintln!("[AVREG] C(keys)@0x{c_ptr:x} dwords:{s}");
        } else { eprintln!("[AVREG] C(keys) ptr NULL"); }
        let mut cr = String::new();
        for i in 0..8u64 { cr.push_str(&format!(" [{i}]=0x{:x}", gq(mgr.wrapping_add(0xc80 + i * 8)))); }
        eprintln!("[AVREG] raw mgr+0xC80 8 qwords:{cr}");
        if v_ptr != 0 {
            let mut s = String::new();
            for i in 0..8u64 {
                let v = gq(v_ptr.wrapping_add(i * 8));
                s.push_str(&format!(" [{i}]=0x{v:x}{}", site(v)));
            }
            eprintln!("[AVREG] V(vals)@0x{v_ptr:x} qwords:{s}");
        } else { eprintln!("[AVREG] V(vals) ptr NULL"); }
        let ent_ptr = gq(mgr.wrapping_add(0xc70));
        let cnt2 = fav_u16(hproc, mgr.wrapping_add(0xcfa)).unwrap_or(0);
        eprintln!("[AVREG] slot_entries @mgr+C70=0x{ent_ptr:x} count[CFA]=0x{cnt2:x}");
        if ent_ptr != 0 {
            for i in 0..(cnt2.min(8) as u64) {
                let e = ent_ptr.wrapping_add(i * 0x18);
                let q0 = gq(e); let q1 = gq(e + 8); let q2 = gq(e + 0x10);
                let mut extra = String::new();
                for (n, v) in [("q0", q0), ("q1", q1), ("q2", q2)] {
                    if let Some(s) = image_site(hproc, v, modules) { extra.push_str(&format!(" {n}={s}")); }
                    if let Some(st) = av_ascii(hproc, v) { extra.push_str(&format!(" {n}_str={st:?}")); }
                }
                eprintln!("[AVREG] slot[{i}] @0x{e:x}: 0x{q0:x} 0x{q1:x} 0x{q2:x}{extra}");
            }
            let blob_end = ent_ptr.wrapping_add((cnt2 as u64) * 0x18);
            if b_ptr > blob_end && b_ptr - blob_end < 0x1000 {
                let n = ((b_ptr - blob_end) / 4).min(24);
                let mut s = String::new();
                for j in 0..n { s.push_str(&format!(" 0x{:x}", read_u32(hproc, blob_end.wrapping_add(j * 4)).unwrap_or(0))); }
                eprintln!("[AVREG] dwords[0..{n}] between slots and B ({} bytes):{s}", b_ptr - blob_end);
            }
        }
        unsafe { ReadProcessMemory(hproc, exe_base.wrapping_add(0x6d30fe8) as *const c_void, hb.as_mut_ptr(), 8, &mut hgot); }
        if hgot == 8 {
            let hs: Vec<String> = hb.iter().map(|b| format!("{b:02x}")).collect();
            eprintln!("[AVREG] handles @exe+0x6d30fe8 = {}", hs.join(" "));
            if a_ptr != 0 && b_ptr != 0 {
                for i in 0..8usize {
                    let h = hb[i] as u64;
                    if h >= 8 { eprintln!("[AVREG] i={i} h=0x{h:02x} (h>=8: A dump is 8 entries)"); continue; }
                    let d = read_u32(hproc, a_ptr.wrapping_add(h * 4)).unwrap_or(0);
                    let idx = ((d >> 15) & 0x1ff) as u64;
                    let obj = gq(b_ptr.wrapping_add(idx * 8));
                    let cls = if obj == 0 { "NULL".to_string() } else {
                        let first = gq(obj);
                        format!("obj=0x{obj:x}{} [obj]=0x{first:x}{}", site(obj), site(first))
                    };
                    eprintln!("[AVREG] i={i} h=0x{h:02x} A[h]=0x{d:08x} idx=0x{idx:x} B[idx]={cls}");
                }
            }
        } else {
            eprintln!("[AVREG] handles read got=0x{hgot:x}");
        }
    }
    let loop_ras = [0x5e50fc5u64, 0x5e50ffdu64, 0x5e51035u64, 0x5e5106du64];
    let mut st = String::new();
    let mut own_i: Option<usize> = None;
    let mut own_off = 0u64;
    for k in 0..24u64 {
        match read_u64(hproc, rsp.wrapping_add(k * 8)) {
            Some(q) => {
                let rva = q.wrapping_sub(exe_base);
                let mut tag = String::new();
                if let Some(i) = loop_ras.iter().position(|&x| x == rva) {
                    tag = format!(" <resolver_call i={i}>");
                    if own_i.is_none() { own_i = Some(i); own_off = k * 8; }
                }
                st.push_str(&format!(" +0x{:x}=0x{:x}{}{tag}", k * 8, q, site(q)));
            }
            None => { st.push_str(&format!(" +0x{:x}=<unreadable>", k * 8)); break; }
        }
    }
    eprintln!("[AVREG] [rsp]=0x{rsp:x} 24 qwords:{st}");
    if let Some(i) = own_i {
        let h = if hgot == 8 { hb[i] as u64 } else { 0xff };
        let d = if a_ptr != 0 && h < 8 { read_u32(hproc, a_ptr.wrapping_add(h * 4)).unwrap_or(0) } else { 0 };
        let idx = ((d >> 15) & 0x1ff) as u64;
        let obj = if b_ptr != 0 { gq(b_ptr.wrapping_add(idx * 8)) } else { 0 };
        eprintln!("[AVREG] own path: [rsp+0x{own_off:x}] -> resolver call i={i} (handler exe+0xb5a490, caller exe+0x5e50f40) h=0x{h:02x} d=0x{d:08x} idx=0x{idx:x} obj=0x{obj:x}{} desc[0]=rax=0x{rax:x}", site(obj));
    } else {
        eprintln!("[AVREG] own path: resolver return address not in [rsp..+0xC0]; crash may be in a later resolve or another caller");
    }
}

fn dump_call_target(hproc: HANDLE, tid: u32, modules: &BTreeMap<u64, String>) {
    if std::env::var("MDBG_DUMP_CALLTARGET").ok().as_deref() != Some("1") { return; }
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { eprintln!("[MEM] OpenThread failed"); return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[MEM] GetThreadContext failed"); unsafe { CloseHandle(hthread); } return;
    }
    let rdx = rd_u64(&ctx.0, 0x88);
    unsafe { CloseHandle(hthread); }
    let p = read_u64(hproc, rdx).unwrap_or(0);
    let fp = read_u64(hproc, p.wrapping_add(0x360)).unwrap_or(0);
    eprintln!("[MEM] rdx=0x{:x} p=0x{:x} fp=0x{:x} fp_site={}", rdx, p, fp, module_site(fp, modules));
    let mut q = String::new();
    for off in (0x300usize..0x340).step_by(8) {
        q.push_str(&format!(" +{:#x}=0x{:016x}", off, read_u64(hproc, p.wrapping_add(off as u64)).unwrap_or(0)));
    }
    eprintln!("[MEM] p+0x300..0x340:{q}");
}

fn dump_frame(hproc: HANDLE, tid: u32) {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 { unsafe { CloseHandle(hthread); } return; }
    let g = |o: usize| rd_u64(&ctx.0, o);
    // x64 CONTEXT: Rbp@0xA0, Rsi@0xA8, R12@0xD8, R13@0xE0.
    let (rbp, rsi, r12) = (g(0xA0), g(0xA8), g(0xD8));
    eprintln!("[FRAME] rbp=0x{:x} r12(this)=0x{:x} rsi=0x{:x}", rbp, r12, rsi);
    for off in [0x70usize, 0x78, 0x98, 0xA0, 0xA8, 0xB0, 0xB8] {
        if let Some(v) = read_u64(hproc, rbp.wrapping_add(off as u64)) {
            eprintln!("[FRAME] [rbp+{:#x}] = 0x{:x}", off, v);
        }
    }
    if let Some(bufp) = read_u64(hproc, r12.wrapping_add(0x18)) {
        eprintln!("[FRAME] [r12+0x18] (srcBuf struct*) = 0x{:x}", bufp);
        if bufp > 0x10000 {
            let ptr = read_u64(hproc, bufp).unwrap_or(0);
            let sz = read_u64(hproc, bufp + 8).unwrap_or(0);
            let b18 = read_u64(hproc, bufp + 0x18).unwrap_or(0);
            eprintln!("[FRAME] srcBuf: dataPtr=0x{:x} size=0x{:x} [+0x18]=0x{:x}", ptr, sz, b18);
            if ptr > 0x10000 {
                let mut buf = [0u8; 48]; let mut got = 0usize;
                unsafe { ReadProcessMemory(hproc, ptr as *const c_void, buf.as_mut_ptr(), 48, &mut got); }
                let hex: String = buf[..got].iter().map(|b| format!("{b:02x}")).collect();
                eprintln!("[FRAME] header data[48] = {hex}");
            }
        }
    }
    unsafe { CloseHandle(hthread); }
}

fn instance_name(hproc: HANDLE, rdi: u64) -> String {
    if rdi < 0x10000 { return "<no-rdi>".to_string(); }
    let q = match read_u64(hproc, rdi.wrapping_add(0xD08)) {
        Some(v) => v,
        None => return "<unreadable>".to_string(),
    };
    if q < 0x10000 { return "<null>".to_string(); }
    let mut b = [0u8; 64];
    let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, q as *const c_void, b.as_mut_ptr(), 64, &mut got) };
    if ok == 0 || got == 0 { return "<unreadable>".to_string(); }
    let end = b[..got].iter().position(|&c| c == 0).unwrap_or(got);
    let s: String = b[..end].iter().map(|&c| if (0x20..0x7f).contains(&c) { c as char } else { '.' }).collect();
    format!("\"{s}\"")
}

fn pool_suffix(hproc: HANDLE, inst: u64) -> String {
    if inst < 0x10000 { return String::new(); }
    let pool = match read_u64(hproc, inst.wrapping_add(0xCF0)) {
        Some(v) if v > 0x10000 => v,
        _ => return String::new(),
    };
    let strings = short_strings(hproc, pool, 0x200);
    if strings.is_empty() { String::new() } else { format!(" pool=[{}]", strings.join(" | ")) }
}

fn key_suffix(hproc: HANDLE, rdx: u64) -> String {
    if rdx < 0x10000 { return format!(" key=<null rdx=0x{rdx:x}>"); }
    let mut parts = Vec::new();
    for i in 0..4u64 {
        match read_u64(hproc, rdx.wrapping_add(i * 8)) {
            Some(v) => parts.push(format!("0x{v:x}")),
            None => return format!(" key=<unreadable rdx=0x{rdx:x}>"),
        }
    }
    let dw = |off: u64| match read_u32(hproc, rdx.wrapping_add(off)) {
        Some(v) => format!("0x{v:08x}"),
        None => "<na>".to_string(),
    };
    format!(" key=[{}] dw10={} dw14={}", parts.join(","), dw(0x10), dw(0x14))
}

fn hit_report(hproc: HANDLE, tid: u32, rva: u64, total: u64, bp_n: u64, start: &std::time::Instant, modules: &BTreeMap<u64, String>, hit_name: bool, hit_key: bool, hit_dump: bool) -> Option<Ctx> {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 {
        eprintln!("[HIT] n={total} k={bp_n} rva=0x{rva:x} tid={tid} t_ms={} ctx=<open-thread-failed>", start.elapsed().as_millis());
        return None;
    }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    let ok = unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) };
    unsafe { CloseHandle(hthread); }
    if ok == 0 {
        eprintln!("[HIT] n={total} k={bp_n} rva=0x{rva:x} tid={tid} t_ms={} ctx=<get-context-failed>", start.elapsed().as_millis());
        return None;
    }
    let g = |o: usize| rd_u64(&ctx.0, o);
    let mut extra = String::new();
    if hit_name {
        let inst = if rva == 0x247c8c0 { g(0x88) } else { g(0xB0) };
        extra.push_str(&format!(" name={}", instance_name(hproc, inst)));
        if rva == 0x247c8c0 {
            extra.push_str(&pool_suffix(hproc, inst));
        }
    }
    if hit_key && rva == 0x247c823 {
        extra.push_str(&key_suffix(hproc, g(0x88)));
    }
    if hit_key && rva == 0x247c828 {
        extra.push_str(if g(0x78) == 0 { " ret=miss" } else { " ret=hit" });
    }
    let rsp = g(0x98);
    let caller = read_u64(hproc, rsp).unwrap_or(0);
    eprintln!("[HIT] n={total} k={bp_n} rva=0x{rva:x} tid={tid} t_ms={} caller={} rsp=0x{rsp:x} rax=0x{:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} rsi=0x{:x} rdi=0x{:x} r10=0x{:x} r11=0x{:x}{extra}",
        start.elapsed().as_millis(), module_site(caller, modules), g(0x78), g(0x80), g(0x88), g(0xB8), g(0xC0), g(0xA8), g(0xB0), g(0xC8), g(0xD0));
    if hit_dump {
        hit_dump_regs(hproc, &ctx);
    }
    Some(ctx)
}

fn hit_dump_regs(hproc: HANDLE, ctx: &Ctx) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    const CAP: u32 = 2000;
    for (name, off) in [("rcx", 0x80usize), ("rdx", 0x88), ("r8", 0xB8), ("r9", 0xC0), ("rdi", 0xB0), ("rsi", 0xA8)] {
        let addr = rd_u64(&ctx.0, off);
        if addr < 0x10000 { continue; }
        if N.load(Ordering::Relaxed) >= CAP { return; }
        let mut q: [Option<u64>; 8] = [None; 8];
        let mut bytes = [0u8; 64];
        let mut known = [false; 64];
        let mut got = 0usize;
        let ok = unsafe { ReadProcessMemory(hproc, addr as *const c_void, bytes.as_mut_ptr(), 64, &mut got) };
        if ok != 0 && got == 64 {
            for i in 0..8 {
                q[i] = Some(rd_u64(&bytes, i * 8));
            }
            known = [true; 64];
        } else {
            for i in 0..8 {
                if let Some(v) = read_u64(hproc, addr.wrapping_add((i * 8) as u64)) {
                    q[i] = Some(v);
                    bytes[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                    for j in 0..8 { known[i * 8 + j] = true; }
                }
            }
            if q.iter().all(|v| v.is_none()) { continue; }
        }
        let n = N.fetch_add(1, Ordering::Relaxed);
        if n >= CAP { return; }
        let qs: Vec<String> = q.iter().map(|v| match v { Some(x) => format!("0x{x:016x}"), None => "na".to_string() }).collect();
        let ascii: String = (0..64usize).map(|i| {
            if !known[i] { return '.'; }
            let c = bytes[i];
            if (0x20..0x7f).contains(&c) { c as char } else { '.' }
        }).collect();
        eprintln!("[DUMP] n={} reg={name} addr=0x{addr:x} q=[{}] ascii=\"{ascii}\"", n + 1, qs.join(" "));
    }
}

fn cstr_ascii(hproc: HANDLE, ptr: u64, max: usize) -> Option<String> {
    if ptr < 0x10000 { return None; }
    let mut b = vec![0u8; max];
    let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, ptr as *const c_void, b.as_mut_ptr(), max, &mut got) };
    if ok == 0 || got < 4 { return None; }
    let end = b[..got].iter().position(|&c| c == 0).unwrap_or(got);
    if end < 3 || !b[..end].iter().all(|&c| (0x20..0x7f).contains(&c)) { return None; }
    Some(String::from_utf8_lossy(&b[..end]).into_owned())
}

fn node_report(hproc: HANDLE, tag: &str, ptr: u64, exe_base: u64) {
    let mgr = read_u64(hproc, exe_base.wrapping_add(0x9dd6ef0)).unwrap_or(0);
    if ptr < 0x10000 {
        eprintln!("[NODE] tag={tag} ptr=0x{ptr:x} <null> mgr=0x{mgr:x}");
        return;
    }
    let vt = read_u64(hproc, ptr).unwrap_or(0);
    let b = read_u64(hproc, ptr.wrapping_add(0xc78)).unwrap_or(0);
    let mut s = String::new();
    let mut nz = 0u32;
    if b > 0x10000 {
        for i in 0..8u64 {
            let v = read_u64(hproc, b.wrapping_add(i * 8)).unwrap_or(0);
            if v != 0 { nz += 1; }
            s.push_str(&format!(" 0x{v:x}"));
        }
    }
    eprintln!("[NODE] tag={tag} ptr=0x{ptr:x} vt=0x{vt:x} mgr=0x{mgr:x} same_mgr={} B(+0xC78)=0x{b:x} nz={nz}/8 B[0..8]:{s}", ptr == mgr);
}

fn mgr_report(hproc: HANDLE, exe_base: u64, tag: &str) {
    let mgr = read_u64(hproc, exe_base.wrapping_add(0x9dd6ef0)).unwrap_or(0);
    if mgr == 0 {
        eprintln!("[MGR] tag={tag} mgr=0");
        return;
    }
    let vt = read_u64(hproc, mgr).unwrap_or(0);
    let a = read_u64(hproc, mgr.wrapping_add(0xc68)).unwrap_or(0);
    let b = read_u64(hproc, mgr.wrapping_add(0xc78)).unwrap_or(0);
    let c = read_u64(hproc, mgr.wrapping_add(0xc80)).unwrap_or(0);
    let cnt = fav_u16(hproc, mgr.wrapping_add(0xcf8)).unwrap_or(0xffff);
    let mut s = String::new();
    let mut nz = 0u32;
    if b > 0x10000 {
        for i in 0..8u64 {
            let v = read_u64(hproc, b.wrapping_add(i * 8)).unwrap_or(0);
            if v != 0 { nz += 1; }
            s.push_str(&format!(" 0x{v:x}"));
        }
    }
    eprintln!("[MGR] tag={tag} mgr=0x{mgr:x} vt=0x{vt:x} A(c68)=0x{a:x} B(c78)=0x{b:x} nz={nz}/8 C(c80)=0x{c:x} cnt(cf8)=0x{cnt:x} B[0..8]:{s}");
}

fn short_strings(hproc: HANDLE, ptr: u64, len: usize) -> Vec<String> {
    let n = len.clamp(16, 0x2000);
    let mut buf = vec![0u8; n];
    let mut got = 0usize;
    unsafe { ReadProcessMemory(hproc, ptr as *const c_void, buf.as_mut_ptr(), n, &mut got); }
    let buf = &buf[..got];
    let mut out = Vec::new();
    for (off, s) in ascii_runs(buf, 5) {
        out.push(format!("+0x{off:x}={s:?}"));
        if out.len() >= 10 { return out; }
    }
    if buf.len() >= 2 {
        let mut i = 0usize;
        while i + 2 <= buf.len() && out.len() < 10 {
            let mut s = String::new();
            let mut j = i;
            while j + 2 <= buf.len() {
                let c = u16::from_le_bytes([buf[j], buf[j + 1]]);
                if !(0x20..=0x7e).contains(&c) { break; }
                s.push(c as u8 as char);
                j += 2;
            }
            if s.chars().count() >= 5 {
                out.push(format!("+0x{i:x}w={s:?}"));
                i = j + 2;
            } else {
                i += 2;
            }
        }
    }
    out
}

fn hit_probe(hproc: HANDLE, tid: u32, rva: u64, ctx: Option<&Ctx>, exe_base: u64, dump_instance_on: bool, blob_dump_on: bool, blob_out: Option<&str>, hit_mgr: bool) {
    if exe_base == 0 { return; }
    let g = |o: usize| ctx.map(|c| rd_u64(&c.0, o)).unwrap_or(0);
    match rva {
        0x247b530 => {
            eprintln!("[FACTORY] name={:?} edx=0x{:x}", cstr_ascii(hproc, g(0x80), 32), g(0x88) as u32);
            mgr_report(hproc, exe_base, "FACTORY");
        }
        0x247b6c0 => {
            node_report(hproc, "LOADER", g(0x80), exe_base);
            mgr_report(hproc, exe_base, "LOADER");
            if blob_dump_on { dump_blob(hproc, tid, blob_out); }
        }
        0x247c8c0 => {
            node_report(hproc, "BINDER", g(0x88), exe_base);
            mgr_report(hproc, exe_base, "BINDER");
            if dump_instance_on { dump_instance(hproc, tid); }
        }
        0x247b5f2 => {
            if dump_instance_on { dump_instance(hproc, tid); }
        }
        0x1adcc20 => {
            eprintln!("[REGISTRY] name={:?} edx=0x{:x}", cstr_ascii(hproc, g(0x80), 40), g(0x88) as u32);
            mgr_report(hproc, exe_base, "REGISTRY");
        }
        0x5e50dd0 => { mgr_report(hproc, exe_base, "GETTER"); }
        0x5e50f40 => {
            mgr_report(hproc, exe_base, "RESOLVER");
            if hit_mgr { dump_hit_mgr(hproc, exe_base); }
        }
        _ => {}
    }
}

fn read_u64(hproc: HANDLE, addr: u64) -> Option<u64> {
    let mut b = [0u8; 8]; let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, addr as *const c_void, b.as_mut_ptr(), 8, &mut got) };
    if ok != 0 && got == 8 { Some(u64::from_le_bytes(b)) } else { None }
}

fn read_u32(hproc: HANDLE, addr: u64) -> Option<u32> {
    let mut b = [0u8; 4]; let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(hproc, addr as *const c_void, b.as_mut_ptr(), 4, &mut got) };
    if ok != 0 && got == 4 { Some(u32::from_le_bytes(b)) } else { None }
}

fn hit_mgr_lines(hproc: HANDLE, exe_base: u64) -> Vec<String> {
    let mut out = Vec::new();
    let mgr = match read_u64(hproc, exe_base + 0x9dd6ef0) {
        Some(v) => v,
        None => { out.push("[MGR] mgr=<unreadable>".to_string()); return out; }
    };
    if mgr == 0 { out.push("[MGR] mgr=0".to_string()); return out; }
    let a = read_u64(hproc, mgr + 0xC68).unwrap_or(0);
    let b = read_u64(hproc, mgr + 0xC78).unwrap_or(0);
    let c = read_u64(hproc, mgr + 0xC80).unwrap_or(0);
    let v = read_u64(hproc, mgr + 0xD78).unwrap_or(0);
    let cnt = fav_u16(hproc, mgr + 0xCF8).unwrap_or(0);
    out.push(format!("[MGR] mgr=0x{mgr:x} A(c68)=0x{a:x} B(c78)=0x{b:x} C(c80)=0x{c:x} V(d78)=0x{v:x} cnt(cf8)=0x{cnt:x}"));
    let mut objs = Vec::new();
    let mut descs = Vec::new();
    let mut vals = Vec::new();
    for i in 0..8u64 {
        objs.push(match read_u64(hproc, b + i * 8) { Some(x) => format!("0x{x:x}"), None => "<na>".to_string() });
        descs.push(match read_u32(hproc, a + i * 4) { Some(x) => format!("0x{x:x}"), None => "<na>".to_string() });
        vals.push(match read_u64(hproc, v + i * 8) { Some(x) => format!("0x{x:x}"), None => "<na>".to_string() });
    }
    out.push(format!("[MGR] B[0..8]: {}", objs.join(" ")));
    out.push(format!("[MGR] A[0..8]: {}", descs.join(" ")));
    out.push(format!("[MGR] V[0..8]: {}", vals.join(" ")));
    out
}

fn dump_hit_mgr(hproc: HANDLE, exe_base: u64) {
    for l in hit_mgr_lines(hproc, exe_base) { eprintln!("{l}"); }
}

fn read_ctx_rdx(_hproc: HANDLE, tid: u32) -> Option<u64> {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { return None; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    let ok = unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) };
    unsafe { CloseHandle(hthread); }
    if ok == 0 { return None; }
    Some(rd_u64(&ctx.0, 0x88))
}

fn blob_file_path(n: u64, out: Option<&str>, extra: &str) -> std::path::PathBuf {
    let base = match out {
        Some(s) if !s.trim().is_empty() => std::path::PathBuf::from(s),
        _ => {
            let temp = std::env::var("TEMP").unwrap_or_else(|_| ".".to_string());
            std::path::Path::new(&temp).join("tombox").join("blob.bin")
        }
    };
    if n <= 1 && extra.is_empty() { return base; }
    let stem = base.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "blob".to_string());
    let stem = format!("{stem}{extra}");
    let name = match base.extension().map(|s| s.to_string_lossy().to_string()) {
        Some(ext) if n <= 1 => format!("{stem}.{ext}"),
        Some(ext) => format!("{stem}_{n}.{ext}"),
        None if n <= 1 => stem,
        None => format!("{stem}_{n}"),
    };
    base.with_file_name(name)
}

fn save_region(hproc: HANDLE, ptr: u64, sizes: &[usize], path: &std::path::Path) -> Option<(usize, usize)> {
    for &size in sizes {
        if size == 0 { continue; }
        let mut buf = vec![0u8; size];
        let mut got = 0usize;
        let ok = unsafe { ReadProcessMemory(hproc, ptr as *const c_void, buf.as_mut_ptr(), size, &mut got) };
        if ok != 0 && got > 0 {
            if let Some(p) = path.parent() { let _ = std::fs::create_dir_all(p); }
            return match std::fs::write(path, &buf[..got]) {
                Ok(_) => Some((size, got)),
                Err(e) => { eprintln!("[BLOBDUMP] write failed out={} err={e}", path.display()); None }
            };
        }
    }
    None
}

fn dump_plan(hproc: HANDLE, ctx: &Ctx) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed) + 1;
    let rdi = rd_u64(&ctx.0, 0xB0);
    let q3 = if rdi >= 0x10000 { read_u64(hproc, rdi.wrapping_add(0x18)).unwrap_or(0) } else { 0 };
    let q5 = if rdi >= 0x10000 { read_u64(hproc, rdi.wrapping_add(0x28)).unwrap_or(0) } else { 0 };
    let q1 = if rdi >= 0x10000 { read_u64(hproc, rdi.wrapping_add(8)) } else { None };
    let mut buf: Vec<u8> = Vec::new();
    let mut saved = "-".to_string();
    if let Some(p) = q1 {
        if p >= 0x10000 {
            buf = read_until_fault(hproc, p, 0x20000);
            if n <= 60 && !buf.is_empty() {
                let temp = std::env::var("TEMP").unwrap_or_else(|_| ".".to_string());
                let dir = std::path::Path::new(&temp).join("tombox").join("plans");
                let _ = std::fs::create_dir_all(&dir);
                let path = dir.join(format!("plan_{n}.bin"));
                if std::fs::write(&path, &buf).is_ok() { saved = path.to_string_lossy().to_string(); }
            }
        }
    }
    let mut dxbc = 0u64;
    let mut xdat = 0u64;
    let mut hash = 0u64;
    let mut zero = 0u64;
    for i in 0..buf.len() {
        if buf[i] == 0 { zero += 1; }
        if i + 4 <= buf.len() {
            let w = &buf[i..i + 4];
            if w == b"DXBC" { dxbc += 1; }
            else if w == b"XDAT" { xdat += 1; }
            else if w == b"HASH" { hash += 1; }
        }
    }
    let len = buf.len();
    let zero_frac = if len == 0 { 0.0 } else { zero as f64 / len as f64 };
    let head: String = buf.iter().take(16).map(|b| format!("{b:02x}")).collect();
    let q1v = q1.unwrap_or(0);
    eprintln!("[PLAN] n={n} rdi=0x{rdi:x} q1=0x{q1v:x} q3=0x{q3:x} flags_q5=0x{q5:x} saved={saved} dxbc={dxbc} xdat={xdat} hash={hash} zero_frac={zero_frac:.3} head={head}");
}

fn dump_blob(hproc: HANDLE, tid: u32, out: Option<&str>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed) + 1;
    let rdx = match read_ctx_rdx(hproc, tid) {
        Some(v) => v,
        None => { eprintln!("[BLOBDUMP] n={n} rdx=<unreadable>"); return; }
    };
    let fmt = |v: Option<u32>| v.map(|x| format!("0x{x:08x}")).unwrap_or_else(|| "<na>".to_string());
    let magic = fmt(read_u32(hproc, rdx));
    let dword4 = fmt(read_u32(hproc, rdx.wrapping_add(4)));
    let path = blob_file_path(n, out, "");
    if n > 16 {
        eprintln!("[BLOBDUMP] n={n} ptr=0x{rdx:x} files-skipped cap=16 magic={magic} dword4={dword4}");
    } else {
        match save_region(hproc, rdx, &[0x40000, 0x10000, 0x4000, 0x1000, 0x200], &path) {
            Some((size, got)) => eprintln!("[BLOBDUMP] n={n} ptr=0x{rdx:x} len=0x{got:x} req=0x{size:x} out={} magic={magic} dword4={dword4}", path.display()),
            None => eprintln!("[BLOBDUMP] n={n} ptr=0x{rdx:x} len=<read-failed> out={} magic={magic} dword4={dword4}", path.display()),
        }
    }
    let data_ptr = {
        let mut hit = if read_u32(hproc, rdx) == Some(0x01066853) { rdx } else { 0 };
        if hit == 0 {
            for i in 0..8u64 {
                let p = read_u64(hproc, rdx.wrapping_add(i * 8)).unwrap_or(0);
                if p > 0x10000 && read_u32(hproc, p) == Some(0x01066853) { hit = p; break; }
            }
        }
        hit
    };
    if data_ptr != 0 {
        let dmagic = read_u32(hproc, data_ptr);
        let dd4 = read_u32(hproc, data_ptr.wrapping_add(4));
        let dpath = blob_file_path(n, out, "_data");
        let dsz = dd4.filter(|&v| (8..=0x40000).contains(&v)).map(|v| v as usize);
        let mut sizes = Vec::new();
        if let Some(s) = dsz { sizes.push(s); }
        sizes.extend_from_slice(&[0x40000usize, 0x10000, 0x4000, 0x1000, 0x200]);
        if n <= 16 {
            match save_region(hproc, data_ptr, &sizes, &dpath) {
                Some((size, got)) => eprintln!("[BLOBDUMP] n={n} data_ptr=0x{data_ptr:x} data_len=0x{got:x} data_req=0x{size:x} data_out={} data_magic={} data_dword4={}", dpath.display(), fmt(dmagic), fmt(dd4)),
                None => eprintln!("[BLOBDUMP] n={n} data_ptr=0x{data_ptr:x} data_len=<read-failed> data_out={} data_magic={} data_dword4={}", dpath.display(), fmt(dmagic), fmt(dd4)),
            }
        } else {
            eprintln!("[BLOBDUMP] n={n} data_ptr=0x{data_ptr:x} data_files-skipped data_magic={} data_dword4={}", fmt(dmagic), fmt(dd4));
        }
        let slen = dd4.filter(|&v| (8..=0x8000).contains(&v)).map(|v| v as usize).unwrap_or(0x800);
        let strs = short_strings(hproc, data_ptr.wrapping_add(8), slen.saturating_sub(8));
        eprintln!("[BLOBDUMP] n={n} data_strings({}): {}", strs.len(), strs.join(" | "));
    }
}

fn dump_instance(hproc: HANDLE, tid: u32) {
    let rdx = match read_ctx_rdx(hproc, tid) {
        Some(v) => v,
        None => { eprintln!("[INST] rdx=<unreadable>"); return; }
    };
    eprintln!("[INST] ptr=0x{rdx:x} tid={tid}");
    let offs: [u64; 20] = [
        0xC38, 0xC40, 0xC48, 0xC50, 0xC58, 0xC60, 0xC68, 0xC70, 0xC78, 0xC80,
        0xC88, 0xC90, 0xC98, 0xCA0, 0xCE0, 0xCE8, 0xCF0, 0xCF8, 0xD00, 0xD08,
    ];
    for off in offs {
        let q = match read_u64(hproc, rdx.wrapping_add(off)) {
            Some(v) => v,
            None => { eprintln!("[INST] +0x{off:04x}=<unreadable>"); continue; }
        };
        if q == 0 { eprintln!("[INST] +0x{off:04x}=0x0"); continue; }
        let mut d = String::new();
        for i in 0..4u64 {
            match read_u32(hproc, q.wrapping_add(i * 4)) {
                Some(v) => d.push_str(&format!(" 0x{v:08x}")),
                None => d.push_str(" <na>"),
            }
        }
        eprintln!("[INST] +0x{off:04x}=0x{q:x} dwords:{d}");
    }
    let b = read_u64(hproc, rdx.wrapping_add(0xC78)).unwrap_or(0);
    let mut q = String::new();
    for i in 0..8u64 {
        q.push_str(&format!(" 0x{:x}", read_u64(hproc, b.wrapping_add(i * 8)).unwrap_or(0)));
    }
    eprintln!("[INST] B(+0xc78)=0x{b:x} entries[0..8]:{q}");
}

fn arm_b_watch(hproc: HANDLE, tid: u32, exe_base: u64) {
    let mgr = read_u64(hproc, exe_base + 0x9dd6ef0).unwrap_or(0);
    if mgr == 0 {
        eprintln!("[BWATCH] mgr=0 at arm point; module table not built");
        return;
    }
    let b = read_u64(hproc, mgr + 0xC78).unwrap_or(0);
    eprintln!("[BWATCH] mgr=0x{mgr:x} B=0x{b:x}");
    let mut q = String::new();
    for i in 0..8u64 {
        q.push_str(&format!(" [{i}]=0x{:x}", read_u64(hproc, b.wrapping_add(i * 8)).unwrap_or(0)));
    }
    eprintln!("[BWATCH] B[0..8]:{q}");
    if b == 0 {
        eprintln!("[BWATCH] B=NULL; data watchpoints not armed");
        return;
    }
    let off = std::env::var("MDBG_WATCH_B_OFF").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    if off % 8 != 0 {
        eprintln!("[BWATCH] offset {off} not 8-byte aligned; data watchpoints not armed");
        return;
    }
    let w = b + off;
    eprintln!("[BWATCH] watched qword at 0x{w:x} (B+0x{off:x})");
    let hthread = unsafe { OpenThread(0x58, 0, tid) };
    if hthread == 0 {
        eprintln!("[BWATCH] OpenThread failed err={}", unsafe { GetLastError() });
        return;
    }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0013u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[BWATCH] GetThreadContext failed err={}", unsafe { GetLastError() });
        unsafe { CloseHandle(hthread); }
        return;
    }
    let dr7: u64 = 0x1 | (0x1 << 16) | (0x3 << 18);
    wr_u64(&mut ctx.0, 0x48, w);
    wr_u64(&mut ctx.0, 0x50, 0);
    wr_u64(&mut ctx.0, 0x58, 0);
    wr_u64(&mut ctx.0, 0x60, 0);
    wr_u64(&mut ctx.0, 0x68, 0);
    wr_u64(&mut ctx.0, 0x70, dr7);
    let ok = unsafe { SetThreadContext(hthread, ctx.0.as_ptr()) };
    let mut chk = Ctx([0u8; 1256]);
    chk.0[0x30..0x34].copy_from_slice(&0x0010_0013u32.to_le_bytes());
    let cok = unsafe { GetThreadContext(hthread, chk.0.as_mut_ptr()) };
    unsafe { CloseHandle(hthread); }
    eprintln!("[BWATCH] tid={tid} armed Dr0=0x{w:x} len=8 rw=write Dr1..Dr3=0 Dr6=0 Dr7=0x{dr7:x} set={ok} aligned={} readback_get={cok} rb_Dr0=0x{:x} rb_Dr7=0x{:x} (this kernel/hypervisor honors only local slot 0)",
        w % 8 == 0, rd_u64(&chk.0, 0x48), rd_u64(&chk.0, 0x70));
}

fn bwatch_data_bp(hproc: HANDLE, tid: u32, exe_base: u64, modules: &BTreeMap<u64, String>) -> bool {
    let hthread = unsafe { OpenThread(0x58, 0, tid) };
    if hthread == 0 { return false; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0013u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        unsafe { CloseHandle(hthread); }
        return false;
    }
    let dr6 = rd_u64(&ctx.0, 0x68);
    if dr6 & 0xF == 0 {
        unsafe { CloseHandle(hthread); }
        return false;
    }
    let g = |o: usize| rd_u64(&ctx.0, o);
    let rip = g(0xF8);
    let rsp = g(0x98);
    eprintln!("[BWATCH-HIT] rip=0x{rip:x} ({}) tid={tid} dr6=0x{dr6:x}", module_site(rip, modules));
    eprintln!("[BWATCH-HIT] rax=0x{:x} rcx=0x{:x} rdx=0x{:x} rsi=0x{:x} rdi=0x{:x} r8=0x{:x} r9=0x{:x} r10=0x{:x} r11=0x{:x}",
        g(0x78), g(0x80), g(0x88), g(0xA8), g(0xB0), g(0xB8), g(0xC0), g(0xC8), g(0xD0));
    let mut st = String::new();
    for k in 0..8u64 {
        match read_u64(hproc, rsp.wrapping_add(k * 8)) {
            Some(v) => st.push_str(&format!(" [{k}]=0x{v:x}")),
            None => { st.push_str(&format!(" [{k}]=<unreadable>")); break; }
        }
    }
    eprintln!("[BWATCH-HIT] [rsp]=0x{rsp:x}:{st}");
    let mgr = read_u64(hproc, exe_base + 0x9dd6ef0).unwrap_or(0);
    let b = if mgr != 0 { read_u64(hproc, mgr + 0xC78).unwrap_or(0) } else { 0 };
    eprintln!("[BWATCH-HIT] mgr=0x{mgr:x} B=0x{b:x}");
    let mut q = String::new();
    for i in 0..8u64 {
        q.push_str(&format!(" [{i}]=0x{:x}", read_u64(hproc, b.wrapping_add(i * 8)).unwrap_or(0)));
    }
    eprintln!("[BWATCH-HIT] B[0..8]:{q}");
    for o in [0x48usize, 0x50, 0x58, 0x60, 0x68, 0x70] {
        wr_u64(&mut ctx.0, o, 0);
    }
    let ok = unsafe { SetThreadContext(hthread, ctx.0.as_ptr()) };
    unsafe { CloseHandle(hthread); }
    eprintln!("[BWATCH-HIT] Dr0..Dr7 cleared set={ok}; terminating debuggee");
    unsafe { TerminateProcess(hproc, 1); }
    true
}

fn remote_sleep(hproc: HANDLE, tid: u32, bp_addr: u64, bp_orig: u8, ms: u32, modules: &BTreeMap<u64, String>) -> bool {
    let own_k32 = unsafe { GetModuleHandleW(wide("kernel32.dll").as_ptr()) } as u64;
    if own_k32 == 0 { return false; }
    let own_sleep = unsafe { GetProcAddress(own_k32 as HANDLE, b"Sleep\0".as_ptr()) } as u64;
    if own_sleep == 0 { return false; }
    let own_rva = own_sleep - own_k32;
    let (child_k32, matched) = match modules.iter().find(|(_, n)| n.eq_ignore_ascii_case("kernel32.dll")) {
        Some((b, _)) => (*b, true),
        None => (own_k32, false),
    };
    let sleep_addr = child_k32 + own_rva;
    let hthread = unsafe { OpenThread(0x58, 0, tid) };
    if hthread == 0 { return false; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 { unsafe { CloseHandle(hthread); } return false; }
    let rsp = rd_u64(&ctx.0, 0x98);
    if rsp < 0x10000 { unsafe { CloseHandle(hthread); } return false; }
    let new_rsp = rsp - 8;
    let ret = bp_addr.to_le_bytes();
    let mut wr = 0usize;
    let wok = unsafe { WriteProcessMemory(hproc, new_rsp as *mut c_void, ret.as_ptr(), 8, &mut wr) };
    if wok == 0 || wr != 8 { unsafe { CloseHandle(hthread); } return false; }
    let ob = [bp_orig];
    unsafe { WriteProcessMemory(hproc, bp_addr as *mut c_void, ob.as_ptr(), 1, &mut wr); }
    wr_u64(&mut ctx.0, 0x98, new_rsp);
    wr_u64(&mut ctx.0, 0x80, ms as u64);
    wr_u64(&mut ctx.0, 0xF8, sleep_addr);
    let eflags = rd_u64(&ctx.0, 0x44) as u32 & !0x100u32;
    wr_u32(&mut ctx.0, 0x44, eflags);
    let set = unsafe { SetThreadContext(hthread, ctx.0.as_ptr()) } != 0;
    let mut rip2 = 0u64;
    let mut rsp2 = 0u64;
    let mut rcx2 = 0u64;
    if set {
        let mut ctx2 = Ctx([0u8; 1256]);
        ctx2.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
        if unsafe { GetThreadContext(hthread, ctx2.0.as_mut_ptr()) } != 0 {
            rip2 = rd_u64(&ctx2.0, 0xF8);
            rsp2 = rd_u64(&ctx2.0, 0x98);
            rcx2 = rd_u64(&ctx2.0, 0x80);
        }
    }
    unsafe { CloseHandle(hthread); }
    eprintln!("[RSLEEP] tid={tid} ms={ms} sleep=0x{sleep_addr:x} child_k32=0x{child_k32:x} own_k32=0x{own_k32:x} matched={matched} set={set} rip_after=0x{rip2:x} rcx_after=0x{rcx2:x} rsp_after=0x{rsp2:x}");
    set
}


fn capture_probe(hproc: HANDLE, tid: u32, xgr_base: u64) {
    let hthread = unsafe { OpenThread(0x48, 0, tid) };
    if hthread == 0 { eprintln!("[PROBE] OpenThread failed"); return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[PROBE] GetThreadContext failed"); unsafe { CloseHandle(hthread); } return;
    }
    let rdi = rd_u64(&ctx.0, 0xB0); // edi = failing HRESULT
    let rsi = rd_u64(&ctx.0, 0xA8); // &service slot
    let hr = rdi as u32;
    eprintln!("[PROBE] FAILING service HRESULT = 0x{:08X}", hr);
    eprintln!("[PROBE] service slot rsi=0x{:x}  (array RVA 0x{:x}, index {})",
        rsi, rsi.wrapping_sub(xgr_base), (rsi.wrapping_sub(xgr_base).wrapping_sub(0x126070)) / 8);
    if let Some(svc) = read_u64(hproc, rsi) {
        eprintln!("[PROBE] service object = 0x{:x} (RVA 0x{:x})", svc, svc.wrapping_sub(xgr_base));
        if let Some(vt) = read_u64(hproc, svc) {
            eprintln!("[PROBE] service vtable = 0x{:x}  (RVA 0x{:x}) <- ask IDA what class/RTTI this is", vt, vt.wrapping_sub(xgr_base));
        }
    }
    unsafe { CloseHandle(hthread); }
}

/// Print rip + code-looking stack values of one thread (skips threads idle in the kernel
/// with no title/compat frames near the top of their stack).
fn dump_thread(hproc: HANDLE, tid: u32, modules: &BTreeMap<u64, String>) {
    let hthread = unsafe { OpenThread(0x0002 | 0x0008 | 0x0040, 0, tid) };
    if hthread == 0 { return; }
    let suspended = unsafe { SuspendThread(hthread) } != u32::MAX;
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    let got_ctx = unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } != 0;
    if !got_ctx {
        if suspended { unsafe { ResumeThread(hthread); } }
        unsafe { CloseHandle(hthread); }
        return;
    }
    let rsp = rd_u64(&ctx.0, 0x98);
    let rip = rd_u64(&ctx.0, 0xF8);
    let mut buf = vec![0u8; 16384];
    let mut got = 0usize;
    unsafe { ReadProcessMemory(hproc, rsp as *const c_void, buf.as_mut_ptr(), buf.len(), &mut got); }
    if suspended { unsafe { ResumeThread(hthread); } }
    let name = |v: u64| modules.range(..=v).next_back().filter(|(b, _)| v - **b < 0x6000000 && v > 0x10000).map(|(b, n)| format!("{} +0x{:x}", n, v - b));
    let mut lines = Vec::new();
    let mut i = 0;
    while i + 8 <= got && lines.len() < 60 {
        if let Some(s) = name(rd_u64(&buf, i)) { lines.push(format!("    [rsp+0x{:x}] {}", i, s)); }
        i += 8;
    }
    let interesting = lines.iter().any(|l| !(l.contains("ntdll") || l.contains("kernel32") || l.contains("KernelBase") || l.contains("KERNELBASE")));
    if interesting {
        eprintln!("[HANG] tid={} rip={}", tid, name(rip).unwrap_or_else(|| format!("0x{:x}", rip)));
        for l in lines { eprintln!("{l}"); }
    }
    unsafe { CloseHandle(hthread); }
}

fn capture_exit(hproc: HANDLE, tid: u32, exe_base: u64, exe_size: u64, modules: &BTreeMap<u64, String>) -> Option<u32> {
    const THREAD_GET_CONTEXT: u32 = 0x0008;
    const THREAD_QUERY_INFORMATION: u32 = 0x0040;
    let hthread = unsafe { OpenThread(THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, tid) };
    if hthread == 0 { eprintln!("[EXIT] OpenThread failed err={}", unsafe { GetLastError() }); return None; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes()); // CONTROL|INTEGER
    if unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } == 0 {
        eprintln!("[EXIT] GetThreadContext failed err={}", unsafe { GetLastError() });
        unsafe { CloseHandle(hthread); } return None;
    }
    let rcx = rd_u64(&ctx.0, 0x80);
    let rsp = rd_u64(&ctx.0, 0x98);
    eprintln!("[EXIT] exitCode arg (rcx)={}  rsp=0x{:x}", rcx as i32, rsp);
    let n = 8192usize;
    let mut buf = vec![0u8; n];
    let mut got = 0usize;
    unsafe { ReadProcessMemory(hproc, rsp as *const c_void, buf.as_mut_ptr(), n, &mut got); }
    eprintln!("[STACK] code-looking stack values, all modules (top first):");
    {
        let mut shown = 0; let mut i = 0;
        while i + 8 <= got && shown < 48 {
            let v = rd_u64(&buf, i);
            if let Some((b, n)) = modules.range(..=v).next_back() {
                if v - b < 0x6000000 && v > 0x10000 {
                    eprintln!("    [rsp+0x{:x}] {} +0x{:x}", i, n, v - b);
                    shown += 1;
                }
            }
            i += 8;
        }
    }
    eprintln!("[EXIT] return addresses on stack that land in the EXE (base 0x{:x}):", exe_base);
    let mut shown = 0; let mut i = 0;
    while i + 8 <= got && shown < 50 {
        let v = rd_u64(&buf, i);
        if v >= exe_base && v < exe_base + exe_size {
            eprintln!("    EXE+0x{:x}", v - exe_base);
            shown += 1;
        }
        i += 8;
    }
    unsafe { CloseHandle(hthread); }
    Some(rcx as u32)
}

fn read_until_fault(hproc: HANDLE, addr: u64, max: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(max);
    let mut a = addr;
    while out.len() < max {
        let page_end = (a | 0xfff) + 1;
        let n = ((page_end - a) as usize).min(max - out.len());
        let mut buf = vec![0u8; n];
        let mut got = 0usize;
        let ok = unsafe { ReadProcessMemory(hproc, a as *const c_void, buf.as_mut_ptr(), n, &mut got) };
        if ok == 0 || got == 0 { break; }
        out.extend_from_slice(&buf[..got]);
        if got < n { break; }
        a += n as u64;
    }
    out
}

fn printable(c: u8) -> bool { (0x20..0x7f).contains(&c) || c == b'\t' || c == b'\n' || c == b'\r' }

fn ascii_runs(buf: &[u8], min: usize) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut s = 0usize;
    for i in 0..=buf.len() {
        let p = i < buf.len() && printable(buf[i]);
        if !p {
            if i - s >= min { out.push((s, String::from_utf8_lossy(&buf[s..i]).into_owned())); }
            s = i + 1;
        }
    }
    out
}

fn leading_ascii(buf: &[u8], min: usize) -> Option<String> {
    let n = buf.iter().position(|&c| !printable(c)).unwrap_or(buf.len());
    if n >= min { Some(String::from_utf8_lossy(&buf[..n]).into_owned()) } else { None }
}

fn stack_module_firsts(stack: &[u8], modules: &BTreeMap<u64, String>) -> Vec<(usize, String, u64)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= stack.len() {
        let v = rd_u64(stack, i);
        if let Some((b, n)) = modules.range(..=v).next_back() {
            if v - b < 0x6000000 && v > 0x10000 && seen.insert(n.to_ascii_lowercase()) {
                out.push((i, n.clone(), v - b));
            }
        }
        i += 8;
    }
    out
}

fn exc_stack_frames(hproc: HANDLE, tid: u32, modules: &BTreeMap<u64, String>, exe_name: &str) {
    let hthread = unsafe { OpenThread(0x0008 | 0x0040, 0, tid) };
    if hthread == 0 { return; }
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    let got_ctx = unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) } != 0;
    unsafe { CloseHandle(hthread); }
    if !got_ctx { return; }
    let rsp = rd_u64(&ctx.0, 0x98);
    let stack = read_until_fault(hproc, rsp, 0x4000);
    let mut bvh = 0u32;
    let mut exe_n = 0u32;
    let mut i = 0;
    while i + 8 <= stack.len() && (bvh < 3 || exe_n < 3) {
        let v = rd_u64(&stack, i);
        if let Some((b, n)) = modules.range(..=v).next_back() {
            if v - b < 0x6000000 && v > 0x10000 {
                if n.eq_ignore_ascii_case("XboxBvhBuilder.dll") && bvh < 3 {
                    eprintln!("    [rsp+0x{:x}] {} +0x{:x}", i, n, v - b);
                    bvh += 1;
                } else if n.eq_ignore_ascii_case(exe_name) && exe_n < 3 {
                    eprintln!("    [rsp+0x{:x}] {} +0x{:x}", i, n, v - b);
                    exe_n += 1;
                }
            }
        }
        i += 8;
    }
}

fn stack_strings(stack: &[u8], modules: &BTreeMap<u64, String>, mut deref: impl FnMut(u64) -> Vec<u8>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (off, s) in ascii_runs(stack, 12) {
        if seen.insert(s.clone()) { out.push(format!("    [rsp+0x{:x}] \"{}\"", off, s.escape_debug())); }
    }
    let mut i = 0;
    while i + 8 <= stack.len() && out.len() < 120 {
        let v = rd_u64(stack, i);
        let in_module = modules.range(..=v).next_back().map_or(false, |(b, _)| v - b < 0x6000000);
        if v > 0x10000 && v < 0x8000_0000_0000 && !in_module {
            if let Some(s) = leading_ascii(&deref(v), 12) {
                if seen.insert(s.clone()) { out.push(format!("    [rsp+0x{:x}] -> 0x{:x} \"{}\"", i, v, s.escape_debug())); }
            }
        }
        i += 8;
    }
    out
}

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCountersEx {
    cb: u32, page_fault_count: u32, peak_working_set: usize, working_set: usize,
    quota_peak_paged_pool: usize, quota_paged_pool: usize, quota_peak_non_paged_pool: usize, quota_non_paged_pool: usize,
    pagefile_usage: usize, peak_pagefile_usage: usize, private_usage: usize,
}

#[repr(C)]
#[derive(Default)]
struct MemoryStatusEx {
    length: u32, memory_load: u32, total_phys: u64, avail_phys: u64, total_page_file: u64, avail_page_file: u64,
    total_virtual: u64, avail_virtual: u64, avail_extended_virtual: u64,
}

#[link(name = "kernel32")]
extern "system" {
    fn K32GetProcessMemoryInfo(h: HANDLE, c: *mut ProcessMemoryCountersEx, cb: u32) -> i32;
    fn GlobalMemoryStatusEx(s: *mut MemoryStatusEx) -> i32;
    fn VirtualQueryEx(h: HANDLE, addr: *const c_void, mbi: *mut Mbi, len: usize) -> usize;
}

fn capture_exit_extra(hproc: HANDLE, tid: u32, modules: &BTreeMap<u64, String>) {
    const MB: f64 = 1048576.0;
    let mut pmc = ProcessMemoryCountersEx { cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32, ..Default::default() };
    if unsafe { K32GetProcessMemoryInfo(hproc, &mut pmc, pmc.cb) } != 0 {
        eprintln!("[EXIT] process memory: private={:.0} MB peak_commit={:.0} MB working_set={:.0} MB peak_ws={:.0} MB",
            pmc.private_usage as f64 / MB, pmc.peak_pagefile_usage as f64 / MB, pmc.working_set as f64 / MB, pmc.peak_working_set as f64 / MB);
    } else {
        eprintln!("[EXIT] K32GetProcessMemoryInfo failed err={}", unsafe { GetLastError() });
    }
    let mut ms = MemoryStatusEx { length: std::mem::size_of::<MemoryStatusEx>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        eprintln!("[EXIT] system memory: load={}% phys avail={:.0}/{:.0} MB commit avail={:.0}/{:.0} MB",
            ms.memory_load, ms.avail_phys as f64 / MB, ms.total_phys as f64 / MB, ms.avail_page_file as f64 / MB, ms.total_page_file as f64 / MB);
    }
    let hthread = unsafe { OpenThread(0x0002 | 0x0008 | 0x0040, 0, tid) };
    if hthread == 0 { return; }
    let suspended = unsafe { SuspendThread(hthread) } != u32::MAX;
    let mut ctx = Ctx([0u8; 1256]);
    ctx.0[0x30..0x34].copy_from_slice(&0x0010_0003u32.to_le_bytes());
    let ok = unsafe { GetThreadContext(hthread, ctx.0.as_mut_ptr()) };
    unsafe { CloseHandle(hthread); }
    if ok == 0 { return; }
    let rsp = rd_u64(&ctx.0, 0x98);
    let stack = read_until_fault(hproc, rsp, 0x10000);
    eprintln!("[EXIT] exiting tid={} stack bytes read={:#x}; first hit of each module (deepest frames show who started the work):", tid, stack.len());
    for (off, n, rva) in stack_module_firsts(&stack, modules) {
        eprintln!("    [rsp+0x{:x}] {} +0x{:x}", off, n, rva);
    }
    eprintln!("[EXIT] strings on the exiting stack and behind its pointers:");
    for l in stack_strings(&stack, modules, |p| read_until_fault(hproc, p, 512)) { eprintln!("{l}"); }
}

fn rd_u16(u: &[u8], o: usize) -> u16 { u16::from_le_bytes([u[o],u[o+1]]) }
fn rd_u32(u: &[u8], o: usize) -> u32 { u32::from_le_bytes([u[o],u[o+1],u[o+2],u[o+3]]) }
fn rd_u64(u: &[u8], o: usize) -> u64 { let mut b=[0u8;8]; b.copy_from_slice(&u[o..o+8]); u64::from_le_bytes(b) }

fn dll_name(hfile: HANDLE) -> String {
    if hfile == 0 || hfile == -1 { return "<nofile>".into(); }
    let mut buf = [0u16; 1024];
    let n = unsafe { GetFinalPathNameByHandleW(hfile, buf.as_mut_ptr(), buf.len() as u32, 0) };
    if n == 0 || n as usize >= buf.len() { return "<?>".into(); }
    let s = String::from_utf16_lossy(&buf[..n as usize]);
    s.rsplit(['\\','/']).next().unwrap_or("?").to_string()
}

fn exc_name(c: u32) -> &'static str {
    match c {
        0xC0000005 => "ACCESS_VIOLATION", 0xC000001D => "ILLEGAL_INSTRUCTION",
        0xE06D7363 => "C++ exception", 0xC0000409 => "fastfail/stack_buffer_overrun",
        0xC0000374 => "heap_corruption", 0x40010006 => "DBG_PRINTEXCEPTION_C",
        0x4001000A => "DBG_PRINTEXCEPTION_WIDE_C", 0xC00000FD => "stack_overflow",
        0xC0000417 => "invalid_crt_param", 0xC06D007E => "module_not_found",
        0xC06D007F => "procedure_not_found", _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_chance_cpp_throws_never_count_but_second_chance_does() {
        let mut g = ExcGate::default();
        for _ in 0..1000 {
            let v = g.note(0xE06D7363, 0x7ff9_ebe9_569a, true, "dxcompiler.dll +0x1234", "hlsl::Exception");
            assert!(!v.strike && !v.terminate);
        }
        for c in [0x406D1388u32, 0x40080201, 0xE0000001, 0x000006BA] {
            for _ in 0..500 { assert!(!g.note(c, 0x7ff9_ebe9_569a, true, "x.dll +0x10", "").strike); }
        }
        assert_eq!(g.strikes, 0);
        let v = g.note(0xE06D7363, 0x7ff9_ebe9_569a, false, "GbxGame.exe +0x99", "std::bad_alloc");
        assert!(v.strike && v.log);
        assert_eq!((g.strikes, g.second), (1, 1));
    }

    #[test]
    fn repeated_hardware_faults_at_one_rip_strike_and_hit_the_cap() {
        let mut g = ExcGate::default();
        assert!(!g.note(0xC0000005, 0x1000, true, "a.exe +0x1", "").strike);
        assert!(!g.note(0xC0000005, 0x2000, true, "a.exe +0x2", "").strike);
        let mut last = None;
        for _ in 0..EXC_STRIKE_CAP { last = Some(g.note(0xC0000005, 0x1000, true, "a.exe +0x1", "")); }
        assert!(last.unwrap().strike);
        assert_eq!(g.strikes, EXC_STRIKE_CAP);
        assert!(g.note(0xC0000005, 0x1000, true, "a.exe +0x1", "").terminate);
    }

    #[test]
    fn each_site_logs_its_first_five_and_the_summary_counts_all() {
        let mut g = ExcGate::default();
        let logs: Vec<bool> = (0..8).map(|_| g.note(0xE06D7363, 1, true, "d.dll +0x5", "T").log).collect();
        assert_eq!(logs, vec![true, true, true, true, true, false, false, false]);
        assert!(g.note(0xE06D7363, 1, true, "e.dll +0x6", "T").log);
        let s = g.summary();
        assert!(s[0].contains("9 exceptions at 2 sites"));
        assert!(s[1].contains("n=8") && s[1].contains("site=d.dll +0x5") && s[1].contains("type=T"));
    }

    #[test]
    fn type_names_come_from_the_throw_info_chain() {
        let image = 0x1_4000_0000u64;
        let mut mem: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let ti = image + 0x100;
        let mut tib = vec![0u8; 16];
        tib[12..16].copy_from_slice(&0x200i32.to_le_bytes());
        mem.insert(ti, tib);
        let mut cta = Vec::new();
        cta.extend_from_slice(&2i32.to_le_bytes());
        cta.extend_from_slice(&0x300i32.to_le_bytes());
        mem.insert(image + 0x200, cta);
        let mut ct = vec![0u8; 8];
        ct[4..8].copy_from_slice(&0x400i32.to_le_bytes());
        mem.insert(image + 0x300, ct);
        let mut td = vec![0u8; 16];
        td.extend_from_slice(b".?AVbad_alloc@std@@\0");
        mem.insert(image + 0x400, td);
        let read = |a: u64, n: usize| -> Vec<u8> {
            for (b, v) in &mem {
                if a >= *b && a < *b + v.len() as u64 {
                    let o = (a - b) as usize;
                    return v[o..(o + n).min(v.len())].to_vec();
                }
            }
            Vec::new()
        };
        assert_eq!(cpp_type_name(read, ti, image).as_deref(), Some("std::bad_alloc"));
        assert_eq!(undecorate_type(".?AUFoo@@"), "Foo");
        assert_eq!(undecorate_type(".?AV?$basic@D@std@@"), ".?AV?$basic@D@std@@");
    }

    #[test]
    fn raise_caller_skips_runtime_frames() {
        let mut m = BTreeMap::new();
        m.insert(0x7ff9_e000_0000u64, "KERNELBASE.dll".to_string());
        m.insert(0x7ff9_d000_0000u64, "VCRUNTIME140.dll".to_string());
        m.insert(0x7ff9_0000_0000u64, "dxcompiler.dll".to_string());
        let vals = [0x7ff9_e000_1000u64, 0x42, 0x7ff9_d000_2000, 0x7ff9_0000_3456];
        let stack: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(first_caller(&stack, &m).as_deref(), Some("dxcompiler.dll +0x3456"));
    }

    fn mods() -> BTreeMap<u64, String> {
        let mut m = BTreeMap::new();
        m.insert(0x7ff9_0000_0000, "nvgpucomp64.dll".to_string());
        m.insert(0x7ff9_1000_0000, "d3d12_xs.dll".to_string());
        m
    }

    #[test]
    fn ascii_runs_keep_long_text_only() {
        let mut b = vec![0u8; 4];
        b.extend_from_slice(b"LLVM ERROR: cannot select");
        b.push(0);
        b.extend_from_slice(b"short");
        b.push(0xff);
        let r = ascii_runs(&b, 12);
        assert_eq!(r, vec![(4, "LLVM ERROR: cannot select".to_string())]);
        assert_eq!(leading_ascii(b"GISelFailure: x\0junk", 12).as_deref(), Some("GISelFailure: x"));
        assert_eq!(leading_ascii(b"tiny\0", 12), None);
    }

    #[test]
    fn module_firsts_list_each_module_once_in_stack_order() {
        let m = mods();
        let vals = [0x7ff9_0000_1234u64, 0x7ff9_0000_5678, 0x1234, 0x7ff9_1000_0042, 0x7ff9_0000_9999];
        let stack: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let r = stack_module_firsts(&stack, &m);
        assert_eq!(r, vec![(0, "nvgpucomp64.dll".to_string(), 0x1234), (0x18, "d3d12_xs.dll".to_string(), 0x42)]);
    }

    #[test]
    fn stack_strings_follow_heap_pointers_but_not_module_code() {
        let m = mods();
        let heap = 0x0000_01c3_6000_0000u64;
        let code = 0x7ff9_0000_4000u64;
        let mut stack: Vec<u8> = Vec::new();
        stack.extend_from_slice(&heap.to_le_bytes());
        stack.extend_from_slice(&code.to_le_bytes());
        stack.extend_from_slice(b"inline stack message\0\0\0\0");
        let mut asked = Vec::new();
        let r = stack_strings(&stack, &m, |p| {
            asked.push(p);
            if p == heap { b"cannot select: %5:_(s32) = G_FOO %3, %4 (in function: main)\0".to_vec() } else { Vec::new() }
        });
        assert!(asked.contains(&heap) && !asked.contains(&code));
        assert!(r.iter().any(|l| l.contains("[rsp+0x10] \"inline stack message\"")));
        assert!(r.iter().any(|l| l.contains("-> 0x1c360000000 \"cannot select: %5:_(s32) = G_FOO %3, %4 (in function: main)\"")));
    }
}