use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use compat_common::record;
use crate::device_wrap::{create_compute_pso_from_container, create_gfx_pso_from_native_desc, DeviceWrapper, Guid};

const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const E_FAIL: i32 = 0x8000_4005u32 as i32;
const LAYOUT_CAP: usize = 1 << 20;
const CONTAINER_CAP: u64 = 16 << 20;
const SCAN_CAP: usize = 256;

struct Entry {
    stage: String,
    file: String,
}

struct Catalog {
    map: HashMap<[u8; 16], Entry>,
}

fn hexval(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn parse_digest(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    if b.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = (hexval(b[2 * i])? << 4) | hexval(b[2 * i + 1])?;
    }
    Some(out)
}

fn digest_hex(d: &[u8; 16]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn load_catalog() -> Option<Catalog> {
    let path = std::env::var_os("TOMBOX_NATIVE_CATALOG")?;
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            record("d3d12_xs", "DeserializeComputePSO_X",
                &format!("native PSO catalog {} unreadable: {e}", std::path::Path::new(&path).display()));
            return None;
        }
    };
    let mut map: HashMap<[u8; 16], Entry> = HashMap::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut f = line.split('\t');
        let (Some(digest), Some(stage), Some(_name), Some(file)) = (f.next(), f.next(), f.next(), f.next()) else {
            continue;
        };
        let Some(d) = parse_digest(digest) else {
            continue;
        };
        map.entry(d).or_insert_with(|| Entry { stage: stage.to_string(), file: file.to_string() });
    }
    if map.is_empty() {
        record("d3d12_xs", "DeserializeComputePSO_X",
            &format!("native PSO catalog {} has no usable entries", std::path::Path::new(&path).display()));
        return None;
    }
    record("d3d12_xs", "DeserializeComputePSO_X",
        &format!("native PSO catalog loaded: {} containers from {}", map.len(), std::path::Path::new(&path).display()));
    Some(Catalog { map })
}

fn catalog() -> Option<&'static Catalog> {
    static C: OnceLock<Option<Catalog>> = OnceLock::new();
    C.get_or_init(load_catalog).as_ref()
}

fn find_digest(layout: &[u8], cat: &Catalog) -> Option<[u8; 16]> {
    let mut i = 0usize;
    let mut scans = 0usize;
    while i + 20 <= layout.len() && scans < SCAN_CAP {
        scans += 1;
        if u32::from_le_bytes([layout[i], layout[i + 1], layout[i + 2], layout[i + 3]]) == 0x43 {
            let mut d = [0u8; 16];
            d.copy_from_slice(&layout[i + 4..i + 20]);
            if cat.map.contains_key(&d) {
                return Some(d);
            }
        }
        i += 4;
    }
    None
}

fn container(digest: &[u8; 16], file: &str) -> Result<Arc<Vec<u8>>, String> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 16], Arc<Vec<u8>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = map.get(digest) {
        return Ok(v.clone());
    }
    let dir = std::env::var_os("TOMBOX_NATIVE_CONTAINERS")
        .ok_or_else(|| "TOMBOX_NATIVE_CONTAINERS is not set".to_string())?;
    let path = std::path::Path::new(&dir).join(file);
    let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.len() > CONTAINER_CAP {
        return Err(format!("{}: {} bytes exceeds the {} byte cap", path.display(), meta.len(), CONTAINER_CAP));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let arc = Arc::new(bytes);
    map.insert(*digest, arc.clone());
    Ok(arc)
}

unsafe fn pair(desc: *const u8, offset: usize) -> (usize, usize) {
    let p = unsafe { core::ptr::read_unaligned(desc.add(offset) as *const u64) } as usize;
    let n = unsafe { core::ptr::read_unaligned(desc.add(offset + 8) as *const u64) } as usize;
    (p, n)
}

pub unsafe extern "system" fn deserialize_compute(
    this: *mut DeviceWrapper,
    desc: *const u8,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    static DESC_LOGS: AtomicUsize = AtomicUsize::new(0);
    static FAIL_LOGS: AtomicUsize = AtomicUsize::new(0);
    static RESULT_LOGS: AtomicUsize = AtomicUsize::new(0);
    if desc.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = core::ptr::null_mut() };
    let Some(cat) = catalog() else {
        if FAIL_LOGS.fetch_add(1, Ordering::Relaxed) < 4 {
            record("d3d12_xs", "DeserializeComputePSO_X",
                "native compute PSO deserialize disabled: TOMBOX_NATIVE_CATALOG is not set or the catalog has no usable entries");
        }
        return E_INVALIDARG;
    };
    let root = unsafe { core::ptr::read_unaligned(desc as *const u64) };
    let (_state_ptr, state_len) = unsafe { pair(desc, 0x08) };
    let (_blob_ptr, blob_len) = unsafe { pair(desc, 0x18) };
    let (_prog_ptr, prog_len) = unsafe { pair(desc, 0x28) };
    let (layout_ptr, layout_len) = unsafe { pair(desc, 0x38) };
    let layout_ok = layout_ptr != 0 && layout_len != 0 && layout_len <= LAYOUT_CAP;
    let layout: &[u8] = if layout_ok {
        unsafe { core::slice::from_raw_parts(layout_ptr as *const u8, layout_len) }
    } else {
        &[]
    };
    let digest = if layout_ok { find_digest(layout, cat) } else { None };
    let entry = digest.as_ref().and_then(|d| cat.map.get(d));
    if DESC_LOGS.fetch_add(1, Ordering::Relaxed) == 0 {
        let d = digest.map(|d| digest_hex(&d)).unwrap_or_else(|| "-".to_string());
        let (name, stage) = match entry {
            Some(e) => (e.file.as_str(), e.stage.as_str()),
            None => ("-", "-"),
        };
        record("d3d12_xs", "DeserializeComputePSO_X", &format!(
            "native compute desc: state={state_len} blob={blob_len} prog={prog_len} layout={layout_len} digest={d} container=\"{name}\" stage={stage}"));
    }
    if !layout_ok {
        if FAIL_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
            record("d3d12_xs", "DeserializeComputePSO_X",
                &format!("native compute layout part missing or oversized: layout={layout_len} (cap {LAYOUT_CAP}) -> E_INVALIDARG"));
        }
        return E_INVALIDARG;
    }
    let Some(digest) = digest else {
        if FAIL_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
            record("d3d12_xs", "DeserializeComputePSO_X",
                &format!("native compute layout has no container digest known to the catalog ({layout_len} bytes scanned) -> E_INVALIDARG"));
        }
        return E_INVALIDARG;
    };
    let Some(entry) = cat.map.get(&digest) else {
        return E_INVALIDARG;
    };
    let buf = match container(&digest, &entry.file) {
        Ok(b) => b,
        Err(e) => {
            if FAIL_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
                record("d3d12_xs", "DeserializeComputePSO_X",
                    &format!("native compute container \"{}\" not loaded ({e}) -> E_INVALIDARG", entry.file));
            }
            return E_INVALIDARG;
        }
    };
    let hr = unsafe { create_compute_pso_from_container(this, root, buf.as_ptr(), buf.len(), riid, ppv) };
    let hr = if hr >= 0 && unsafe { *ppv }.is_null() { E_FAIL } else { hr };
    if RESULT_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
        record("d3d12_xs", "DeserializeComputePSO_X", &format!(
            "native compute PSO container=\"{}\" stage={} digest={} {}B hr={hr:#010x}",
            entry.file, entry.stage, digest_hex(&digest), buf.len()));
    }
    hr
}

const GFX_NATIVE_DESC_SIZE: usize = 0x108;
const GFX_DESC_SIZE: usize = 0x290;
const STATE_A_TAG: u32 = 0x4005_d800;
const STATE_B_MIN: usize = 0x50;
const RECORDS_CAP: usize = 1 << 20;
const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;
const STAGE_SLOTS: [(&str, usize); 5] = [("vs", 0x08), ("ps", 0x18), ("ds", 0x28), ("hs", 0x38), ("gs", 0x48)];

struct GfxStateA {
    shader_mask: u32,
    color_control: u32,
    target_mask: u32,
    blend: [u32; 8],
    clip_cntl: u32,
    sc_mode_cntl: u32,
    poly_clamp: f32,
    poly_scale: f32,
    poly_offset: f32,
    depth_control: u32,
    stencil_control: u32,
    refmask: u32,
    refmask_bf: u32,
}

struct GfxInputElem {
    name: Vec<u8>,
    index: u32,
    format: u32,
    slot: u32,
    offset: u32,
    class: u32,
    step: u32,
}

struct GfxStateB {
    formats: [u8; 8],
    sample_mask: u32,
    dsv_format: u8,
    rt_count: u8,
    topology: u8,
    sample_count: u8,
    elems: Vec<GfxInputElem>,
}

struct GfxStage {
    stage: &'static str,
    file: String,
    data: Arc<Vec<u8>>,
}

struct GfxPlan {
    root: u64,
    state_a_len: usize,
    state_b_len: usize,
    a: GfxStateA,
    b: GfxStateB,
    stages: [Option<GfxStage>; 5],
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()))
}

fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap()))
}

fn put32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(d: &mut [u8], o: usize, v: u64) {
    d[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

fn putf(d: &mut [u8], o: usize, v: f32) {
    put32(d, o, v.to_bits());
}

fn find_digest_records(layout: &[u8], cat: &Catalog) -> Option<[u8; 16]> {
    let mut i = 0usize;
    while i + 20 <= layout.len() {
        if u32::from_le_bytes([layout[i], layout[i + 1], layout[i + 2], layout[i + 3]]) == 0x43 {
            let mut d = [0u8; 16];
            d.copy_from_slice(&layout[i + 4..i + 20]);
            if cat.map.contains_key(&d) {
                return Some(d);
            }
        }
        i += 4;
    }
    None
}

fn read_state_a(b: &[u8]) -> Result<GfxStateA, String> {
    let tag = u32_at(b, 0).ok_or_else(|| "state A is shorter than 4 bytes".to_string())?;
    if tag & !0x18 != STATE_A_TAG {
        return Err(format!("state A first word {tag:#010x} is not a graphics state block"));
    }
    let shift = match b.len() {
        380..=420 => 0usize,
        464..=520 => 84,
        n => return Err(format!("state A is {n} bytes; known layouts are 380..420 (shift 0) and 464..520 (shift 84)")),
    };
    let r = |o: usize| u32_at(b, o + shift).ok_or_else(|| format!("state A truncated reading +{o:#x} (shift {shift})"));
    let rf = |o: usize| -> Result<f32, String> { Ok(f32::from_bits(r(o)?)) };
    let mut blend = [0u32; 8];
    for (i, v) in blend.iter_mut().enumerate() {
        *v = r(0xd0 + 4 * i)?;
    }
    Ok(GfxStateA {
        shader_mask: r(0x78)?,
        color_control: r(0x7c)?,
        target_mask: r(0xcc)?,
        blend,
        clip_cntl: r(0x9c)?,
        sc_mode_cntl: r(0xa0)?,
        poly_clamp: rf(0xac)?,
        poly_scale: rf(0xb0)?,
        poly_offset: rf(0xb4)?,
        depth_control: r(0xb8)?,
        stencil_control: r(0xbc)?,
        refmask: r(0xc0)?,
        refmask_bf: r(0xc4)?,
    })
}

fn parse_state_b(b: &[u8]) -> Result<GfxStateB, String> {
    if b.len() < STATE_B_MIN {
        return Err(format!("state B is {} bytes, shorter than the {STATE_B_MIN}-byte header", b.len()));
    }
    let rd = |o: usize| u32_at(b, o).ok_or_else(|| format!("state B truncated reading +{o:#x}"));
    let formats: [u8; 8] = b[0x10..0x18].try_into().unwrap();
    let rt_count = b[0x25];
    if rt_count > 8 {
        return Err(format!("state B render target count {rt_count} exceeds 8"));
    }
    let count = rd(0x4c)? as usize;
    if count > 64 {
        return Err(format!("state B input layout has {count} elements (cap 64)"));
    }
    let mut off = 0x50usize;
    let mut elems = Vec::with_capacity(count);
    for i in 0..count {
        let name_len = rd(off)? as usize;
        if !(2..=256).contains(&name_len) {
            return Err(format!("state B input element {i} name length {name_len} outside 2..256"));
        }
        let name = b.get(off + 4..off + 4 + name_len).ok_or_else(|| format!("state B input element {i} name is truncated"))?.to_vec();
        if name.last() != Some(&0) {
            return Err(format!("state B input element {i} name is not NUL-terminated"));
        }
        let f = off + 4 + name_len;
        let mut v = [0u32; 6];
        for (j, x) in v.iter_mut().enumerate() {
            *x = rd(f + 4 * j)?;
        }
        off = f + 24;
        elems.push(GfxInputElem { name, index: v[0], format: v[1], slot: v[2], offset: v[3], class: v[4], step: v[5] });
    }
    Ok(GfxStateB {
        formats,
        sample_mask: rd(0x1c)?,
        dsv_format: b[0x24],
        rt_count,
        topology: b[0x26],
        sample_count: b[0x28],
        elems,
    })
}

fn blend_factor(v: u32) -> u32 {
    const T: [u32; 21] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0, 0, 14, 15, 16, 17, 18, 19, 20, 21];
    T.get(v as usize).copied().unwrap_or(0)
}

fn alpha_factor(v: u32) -> u32 {
    match v {
        2 => 5,
        3 => 6,
        8 => 7,
        9 => 8,
        15 => 18,
        16 => 19,
        _ => blend_factor(v),
    }
}

fn blend_op(v: u32) -> u32 {
    const T: [u32; 5] = [1, 2, 4, 5, 3];
    T.get(v as usize).copied().unwrap_or(1)
}

fn stencil_op(v: u32, operand: u32) -> u32 {
    match v {
        0 => 1,
        1 => 2,
        3 => 3,
        7 => 6,
        5 if operand == 1 => 4,
        6 if operand == 1 => 5,
        8 if operand == 1 => 7,
        9 if operand == 1 => 8,
        _ => 1,
    }
}

fn stage_index(stage: &str) -> Option<usize> {
    STAGE_SLOTS.iter().position(|(n, _)| *n == stage)
}

fn gfx_plan(head: &[u8], cat: &Catalog) -> Result<GfxPlan, (i32, String)> {
    if head.len() < GFX_NATIVE_DESC_SIZE {
        return Err((E_INVALIDARG, format!("native graphics desc is {} bytes, shorter than {GFX_NATIVE_DESC_SIZE:#x}", head.len())));
    }
    let root = u64_at(head, 0).unwrap_or(0);
    if root == 0 {
        return Err((E_INVALIDARG, "native graphics desc has a null root signature".to_string()));
    }
    let (a_ptr, a_len) = (u64_at(head, 0x08).unwrap_or(0), u64_at(head, 0x10).unwrap_or(0) as usize);
    if a_ptr == 0 || a_len == 0 {
        return Err((E_INVALIDARG, "native graphics desc has no state A part".to_string()));
    }
    if a_len > LAYOUT_CAP {
        return Err((E_INVALIDARG, format!("state A is {a_len} bytes (cap {LAYOUT_CAP})")));
    }
    let a = unsafe { core::slice::from_raw_parts(a_ptr as *const u8, a_len) };
    let a = read_state_a(a).map_err(|e| (E_INVALIDARG, format!("state A decode failed: {e}")))?;
    let (b_ptr, b_len) = (u64_at(head, 0x18).unwrap_or(0), u64_at(head, 0x20).unwrap_or(0) as usize);
    if b_ptr == 0 || b_len == 0 {
        return Err((E_INVALIDARG, "native graphics desc has no state B part".to_string()));
    }
    if b_len > LAYOUT_CAP {
        return Err((E_INVALIDARG, format!("state B is {b_len} bytes (cap {LAYOUT_CAP})")));
    }
    let b = unsafe { core::slice::from_raw_parts(b_ptr as *const u8, b_len) };
    let b = parse_state_b(b).map_err(|e| (E_INVALIDARG, format!("state B decode failed: {e}")))?;
    let mut stages: [Option<GfxStage>; 5] = Default::default();
    for k in 0..7usize {
        let base = 0x28 + 0x20 * k;
        let prog = u64_at(head, base).unwrap_or(0) != 0 && u64_at(head, base + 8).unwrap_or(0) != 0;
        let rp = u64_at(head, base + 0x10).unwrap_or(0);
        let rn = u64_at(head, base + 0x18).unwrap_or(0) as usize;
        let rec = rp != 0 && rn != 0;
        if !prog && !rec {
            continue;
        }
        if !rec {
            return Err((E_INVALIDARG, format!("shader block {k} has a program part but no records part")));
        }
        if rn > RECORDS_CAP {
            return Err((E_INVALIDARG, format!("shader block {k} records are {rn} bytes (cap {RECORDS_CAP})")));
        }
        let records = unsafe { core::slice::from_raw_parts(rp as *const u8, rn) };
        let digest = find_digest_records(records, cat)
            .ok_or_else(|| (E_INVALIDARG, format!("shader block {k} records ({rn} bytes) carry no container digest known to the catalog")))?;
        let entry = cat.map.get(&digest).expect("digest came from the catalog");
        if entry.stage == "ms" {
            return Err((E_NOTIMPL, format!("shader block {k} container \"{}\" is a mesh shader stage", entry.file)));
        }
        let Some(slot) = stage_index(&entry.stage) else {
            return Err((E_INVALIDARG, format!("shader block {k} container \"{}\" has stage \"{}\", not a graphics stage", entry.file, entry.stage)));
        };
        if stages[slot].is_some() {
            return Err((E_INVALIDARG, format!("graphics pipeline has two {} stage blocks", STAGE_SLOTS[slot].0)));
        }
        let data = container(&digest, &entry.file)
            .map_err(|e| (E_INVALIDARG, format!("shader block {k} container \"{}\" not loaded: {e}", entry.file)))?;
        stages[slot] = Some(GfxStage { stage: STAGE_SLOTS[slot].0, file: entry.file.clone(), data });
    }
    if stages[0].is_none() {
        return Err((E_INVALIDARG, "native graphics desc resolves no vertex shader block".to_string()));
    }
    Ok(GfxPlan { root, state_a_len: a_len, state_b_len: b_len, a, b, stages })
}

fn fill_gfx_desc(plan: &GfxPlan) -> Result<(Vec<u8>, Vec<u8>), String> {
    static NOTES: [AtomicUsize; 3] = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];
    let a = &plan.a;
    let b = &plan.b;
    let samples = if b.sample_count == 0 { 1u32 } else { b.sample_count as u32 };
    let mut d = vec![0u8; GFX_DESC_SIZE];
    if std::env::var_os("TOMBOX_NATIVE_PSO_ROOT_AUTO").is_some() {
        static ROOT_AUTO_LOGS: AtomicUsize = AtomicUsize::new(0);
        if ROOT_AUTO_LOGS.fetch_add(1, Ordering::Relaxed) == 0 {
            record("d3d12_xs", "DeserializeGraphicsPSO_X", &format!(
                "native: TOMBOX_NATIVE_PSO_ROOT_AUTO=1, leaving the D3D12 desc root signature null instead of the title's {:#x} so the create path synthesizes it from the shaders",
                plan.root));
        }
    } else {
        put64(&mut d, 0x00, plan.root);
    }
    for (i, s) in plan.stages.iter().enumerate() {
        if let Some(s) = s {
            let o = STAGE_SLOTS[i].1;
            put64(&mut d, o, s.data.as_ptr() as u64);
            put64(&mut d, o + 8, s.data.len() as u64);
        }
    }
    let mode = (a.color_control >> 4) & 7;
    put32(&mut d, 0x78, 0);
    put32(&mut d, 0x7c, 1);
    for i in 0..8usize {
        let c = a.blend[i];
        let enable = (c >> 30) & 1;
        let separate = (c >> 29) & 1;
        let src = blend_factor(c & 0x1f);
        let dst = blend_factor((c >> 8) & 0x1f);
        let op = blend_op((c >> 5) & 7);
        let (asrc, adst, aop) = if separate != 0 {
            (alpha_factor((c >> 16) & 0x1f), alpha_factor((c >> 24) & 0x1f), blend_op((c >> 21) & 7))
        } else {
            (src, dst, op)
        };
        let mask = if mode == 0 || i >= b.rt_count as usize {
            0
        } else {
            ((a.shader_mask >> (4 * i)) & 0xf) & ((a.target_mask >> (4 * i)) & 0xf)
        };
        let o = 0x80 + i * 40;
        put32(&mut d, o, enable);
        put32(&mut d, o + 4, 0);
        put32(&mut d, o + 8, src);
        put32(&mut d, o + 12, dst);
        put32(&mut d, o + 16, op);
        put32(&mut d, o + 20, asrc);
        put32(&mut d, o + 24, adst);
        put32(&mut d, o + 28, aop);
        put32(&mut d, o + 32, 4);
        d[o + 36] = mask as u8;
    }
    put32(&mut d, 0x1c0, b.sample_mask);
    let poly_mode = (a.sc_mode_cntl >> 3) & 3;
    if poly_mode != 0 && NOTES[0].fetch_add(1, Ordering::Relaxed) < 4 {
        record("d3d12_xs", "DeserializeGraphicsPSO_X", &format!(
            "native: PA_SU_SC_MODE_CNTL POLY_MODE={poly_mode} has no D3D12 fill mode here; using SOLID"));
    }
    let cull_front = a.sc_mode_cntl & 1;
    let cull_back = (a.sc_mode_cntl >> 1) & 1;
    let cull = if cull_front != 0 && cull_back == 0 {
        2
    } else if cull_back != 0 && cull_front == 0 {
        3
    } else {
        1
    };
    let ccw = ((a.sc_mode_cntl >> 2) & 1) ^ 1;
    let znear = (a.clip_cntl >> 26) & 1;
    let zfar = (a.clip_cntl >> 27) & 1;
    let clip_ok = ((a.clip_cntl >> 19) & 1) == 1 && znear == zfar;
    if !clip_ok && NOTES[1].fetch_add(1, Ordering::Relaxed) < 4 {
        record("d3d12_xs", "DeserializeGraphicsPSO_X", &format!(
            "native: PA_CL_CLIP_CNTL={:#010x} does not carry a D3D12 clip space (bit19={} zclip={}/{}); DepthClipEnable defaults to 1",
            a.clip_cntl, (a.clip_cntl >> 19) & 1, znear, zfar));
    }
    let front_en = ((a.sc_mode_cntl >> 11) & 1) | ((a.sc_mode_cntl >> 12) & 1);
    let (bias, bias_clamp, slope) = if front_en != 0 {
        (a.poly_offset as i32, a.poly_clamp, a.poly_scale / 16.0)
    } else {
        (0i32, 0.0f32, 0.0f32)
    };
    put32(&mut d, 0x1c4, 3);
    put32(&mut d, 0x1c8, cull);
    put32(&mut d, 0x1cc, ccw);
    put32(&mut d, 0x1d0, bias as u32);
    putf(&mut d, 0x1d4, bias_clamp);
    putf(&mut d, 0x1d8, slope);
    put32(&mut d, 0x1dc, if clip_ok && znear != 0 { 0 } else { 1 });
    put32(&mut d, 0x1e0, if samples > 1 { 1 } else { 0 });
    put32(&mut d, 0x1e4, 0);
    put32(&mut d, 0x1e8, 0);
    put32(&mut d, 0x1ec, 0);
    let db = a.depth_control;
    let defaults = (db & 0xC000_0000) != 0 || (db & 0x8) != 0;
    let (mut depth_en, mut depth_write, depth_func, mut stencil_en) = if defaults {
        (1u32, 1u32, 8u32, 0u32)
    } else {
        ((db >> 1) & 1, if (db >> 2) & 1 != 0 { 1 } else { 0 }, ((db >> 4) & 7) + 1, db & 1)
    };
    let mut two_sided = if defaults { false } else { (db >> 7) & 1 != 0 };
    let mut front_func = if defaults { 8 } else { ((db >> 8) & 7) + 1 };
    let mut back_func = if defaults { 8 } else { ((db >> 20) & 7) + 1 };
    let mut front_ops = [1u32, 1, 1];
    let mut back_ops = [1u32, 1, 1];
    let mut read = 0xffu32;
    let mut write = 0xffu32;
    if !defaults && stencil_en != 0 {
        let sc = a.stencil_control;
        let fo = (a.refmask >> 24) & 0xff;
        let bo = (a.refmask_bf >> 24) & 0xff;
        front_ops = [stencil_op(sc & 0xf, fo), stencil_op((sc >> 8) & 0xf, fo), stencil_op((sc >> 4) & 0xf, fo)];
        back_ops = [stencil_op((sc >> 12) & 0xf, bo), stencil_op((sc >> 20) & 0xf, bo), stencil_op((sc >> 16) & 0xf, bo)];
        let fr = (a.refmask >> 8) & 0xff;
        let fw = (a.refmask >> 16) & 0xff;
        let br = (a.refmask_bf >> 8) & 0xff;
        let bw = (a.refmask_bf >> 16) & 0xff;
        if two_sided && (fr != br || fw != bw) {
            if NOTES[2].fetch_add(1, Ordering::Relaxed) < 4 {
                record("d3d12_xs", "DeserializeGraphicsPSO_X", &format!(
                    "native: two-sided stencil masks differ (front {fr:#x}/{fw:#x}, back {br:#x}/{bw:#x}) and the D3D12 desc has one mask pair; stencil disabled"));
            }
            stencil_en = 0;
            two_sided = false;
            front_func = 8;
            back_func = 8;
            front_ops = [1, 1, 1];
            back_ops = [1, 1, 1];
        } else {
            read = fr;
            write = fw;
        }
    }
    if !two_sided {
        back_func = front_func;
        back_ops = front_ops;
    }
    if b.dsv_format == 0 {
        depth_en = 0;
        stencil_en = 0;
    }
    if depth_en == 0 {
        depth_write = 0;
    }
    put32(&mut d, 0x1f0, depth_en);
    put32(&mut d, 0x1f4, depth_write);
    put32(&mut d, 0x1f8, depth_func);
    put32(&mut d, 0x1fc, stencil_en);
    d[0x200] = read as u8;
    d[0x201] = write as u8;
    put32(&mut d, 0x204, front_ops[0]);
    put32(&mut d, 0x208, front_ops[1]);
    put32(&mut d, 0x20c, front_ops[2]);
    put32(&mut d, 0x210, front_func);
    put32(&mut d, 0x214, back_ops[0]);
    put32(&mut d, 0x218, back_ops[1]);
    put32(&mut d, 0x21c, back_ops[2]);
    put32(&mut d, 0x220, back_func);
    let n = b.elems.len();
    let mut layout = vec![0u8; n * 32];
    for (i, e) in b.elems.iter().enumerate() {
        let o = i * 32;
        put64(&mut layout, o, e.name.as_ptr() as u64);
        put32(&mut layout, o + 8, e.index);
        put32(&mut layout, o + 12, e.format);
        put32(&mut layout, o + 16, e.slot);
        put32(&mut layout, o + 20, e.offset);
        put32(&mut layout, o + 24, e.class);
        put32(&mut layout, o + 28, e.step);
    }
    put64(&mut d, 0x228, if layout.is_empty() { 0 } else { layout.as_ptr() as u64 });
    put32(&mut d, 0x230, n as u32);
    put32(&mut d, 0x238, 0);
    let t = (b.topology & 0xf) as u32;
    if t > 4 {
        return Err(format!("state B topology byte {:#x} has no D3D12 primitive topology type", b.topology));
    }
    put32(&mut d, 0x23c, if t == 0 { 3 } else { t });
    put32(&mut d, 0x240, b.rt_count as u32);
    for i in 0..8usize {
        let f = if i < b.rt_count as usize { b.formats[i] as u32 } else { 0 };
        put32(&mut d, 0x244 + 4 * i, f);
    }
    put32(&mut d, 0x264, b.dsv_format as u32);
    put32(&mut d, 0x268, samples);
    put32(&mut d, 0x26c, 0);
    put32(&mut d, 0x270, 0);
    put64(&mut d, 0x278, 0);
    put64(&mut d, 0x280, 0);
    put32(&mut d, 0x288, 0);
    Ok((d, layout))
}

pub unsafe extern "system" fn deserialize_gfx(
    this: *mut DeviceWrapper,
    desc: *const u8,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    static RESULT_LOGS: AtomicUsize = AtomicUsize::new(0);
    static FAIL_LOGS: AtomicUsize = AtomicUsize::new(0);
    if desc.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = core::ptr::null_mut() };
    let Some(cat) = catalog() else {
        if FAIL_LOGS.fetch_add(1, Ordering::Relaxed) < 4 {
            record("d3d12_xs", "DeserializeGraphicsPSO_X",
                "native graphics PSO deserialize disabled: TOMBOX_NATIVE_CATALOG is not set or the catalog has no usable entries");
        }
        return E_INVALIDARG;
    };
    let head = unsafe { core::slice::from_raw_parts(desc, GFX_NATIVE_DESC_SIZE).to_vec() };
    let plan = match gfx_plan(&head, cat) {
        Ok(p) => p,
        Err((hr, why)) => {
            if FAIL_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
                record("d3d12_xs", "DeserializeGraphicsPSO_X", &format!("native graphics desc rejected: {why} -> {hr:#x}"));
            }
            return hr;
        }
    };
    let (mut d, _layout) = match fill_gfx_desc(&plan) {
        Ok(v) => v,
        Err(why) => {
            if FAIL_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
                record("d3d12_xs", "DeserializeGraphicsPSO_X", &format!("native graphics desc rejected: {why} -> {E_INVALIDARG:#x}"));
            }
            return E_INVALIDARG;
        }
    };
    let hr = unsafe { create_gfx_pso_from_native_desc(this, d.as_mut_ptr(), riid, ppv) };
    let hr = if hr >= 0 && unsafe { *ppv }.is_null() { E_FAIL } else { hr };
    if RESULT_LOGS.fetch_add(1, Ordering::Relaxed) < 24 {
        let stages: Vec<String> = plan.stages.iter().flatten().map(|s| format!("{}=\"{}\"", s.stage, s.file)).collect();
        let b = &plan.b;
        record("d3d12_xs", "DeserializeGraphicsPSO_X", &format!(
            "native: stateA={} stateB={} stages=[{}] rt={} dsv={} topo={} samples={} elems={} -> hr={hr:#x}",
            plan.state_a_len, plan.state_b_len, stages.join(" "), b.rt_count, b.dsv_format, b.topology & 0xf, b.sample_count, b.elems.len()));
    }
    hr
}
