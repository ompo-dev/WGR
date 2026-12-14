// muguet - gpu.rs
// Constantin Clerc (c22dev) - 0.1

use crate::mem_base_len;
use regex::Regex;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use wasmtime::SharedMemory;
use wgpu::util::DeviceExt;
use wgpu::*;

const RING_DATA: u64 = 64;
pub fn native_backends() -> Backends {
    if cfg!(windows) {
        match std::env::var("WGR_GPU_BACKEND").ok().as_deref() {
            Some("dx12") => Backends::DX12,
            Some("vulkan") => Backends::VULKAN,
            _ => Backends::DX12 | Backends::VULKAN,
        }
    } else {
        Backends::METAL
    }
}
const BIND_SRV: u32 = 0x8;
const BIND_RT: u32 = 0x20;
const BIND_DS: u32 = 0x40;
const BIND_UAV: u32 = 0x80;
const RING_CHUNK: u64 = 8 << 20;
const DEFAULT_UNIFORM_CHUNK: u64 = 4 << 20;
static LOGICAL_CPUS: LazyLock<usize> =
    LazyLock::new(|| std::thread::available_parallelism().map_or(1, |n| n.get()));

fn default_encoder_workers(logical_cpus: usize) -> usize {
    if logical_cpus >= 12 {
        6
    } else if logical_cpus >= 8 {
        4
    } else {
        2
    }
}

fn renderer_switch(raw: Option<&str>, default: bool) -> bool {
    match raw {
        Some("1") => true,
        Some("0") => false,
        _ => default,
    }
}

static PARALLEL_FINISH: LazyLock<bool> = LazyLock::new(|| {
    renderer_switch(
        std::env::var("WGR_PARALLEL_FINISH").ok().as_deref(),
        *LOGICAL_CPUS >= 8,
    )
});

#[cfg(test)]
#[test]
fn default_renderer_profile_scales_workers_and_preserves_opt_out() {
    assert_eq!(default_encoder_workers(20), 6);
    assert_eq!(default_encoder_workers(8), 4);
    assert_eq!(default_encoder_workers(4), 2);
    assert!(renderer_switch(None, true));
    assert!(!renderer_switch(Some("0"), true));
    assert!(renderer_switch(Some("1"), false));
    assert!(!renderer_switch(Some("invalid"), false));
}
static UNIFORM_CHUNK_BYTES: LazyLock<u64> = LazyLock::new(|| {
    std::env::var("WGR_UNIFORM_CHUNK_MIB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| matches!(v, 2 | 4 | 8))
        .map_or(DEFAULT_UNIFORM_CHUNK, |v| v << 20)
});
const UBO_WINDOW: u64 = 65536;
const FRAME_SLOTS: usize = 3;
static UNIFORM_FRAME_SLOTS: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("WGR_UNIFORM_FRAME_SLOTS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n == 2 || n == 3)
        .unwrap_or(FRAME_SLOTS)
});
const PIPELINE_WAIT: Duration = Duration::from_millis(8);
const SHADER_RETRY_DELAY: Duration = Duration::from_secs(5);

fn shader_retry_ready(failed_at: Option<&Instant>, now: Instant) -> bool {
    failed_at.is_none_or(|last| now.saturating_duration_since(*last) >= SHADER_RETRY_DELAY)
}

#[cfg(test)]
mod shader_retry_tests {
    use super::*;

    #[test]
    fn transient_shader_failures_retry_after_cooldown() {
        let now = Instant::now();
        assert!(shader_retry_ready(None, now));
        assert!(!shader_retry_ready(
            Some(&(now - Duration::from_secs(4))),
            now
        ));
        assert!(shader_retry_ready(Some(&(now - SHADER_RETRY_DELAY)), now));
    }
}
/// Browser parity: never drop a cold deferred-lighting draw solely because a
/// normal frame already spent its 8 ms compilation allowance.
const LIGHT_PIPELINE_WAIT: Duration = Duration::from_millis(1200);
static PED_GBUFFER_DUMPED: AtomicBool = AtomicBool::new(false);
/// Diagnostic A/B only. A native occlusion query that incorrectly reports
/// zero can hide an entire block of city geometry without a WebGPU error.
static FORCE_OCCLUSION_VISIBLE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_DIAG_OCCLUSION_VISIBLE").as_deref() == Ok("1"));
static OCCLUSION_ZERO: AtomicU64 = AtomicU64::new(0);
static OCCLUSION_NONZERO: AtomicU64 = AtomicU64::new(0);
static OCCLUSION_EMPTY: AtomicU64 = AtomicU64::new(0);
static OCCLUSION_INCOMPLETE: AtomicU64 = AtomicU64::new(0);
static OCCLUSION_EXHAUSTED: AtomicU64 = AtomicU64::new(0);
static PED_GBUFFER_DUMP_AFTER_PRESENTS: LazyLock<u64> = LazyLock::new(|| {
    std::env::var("MUGUET_PED_GBUFFER_AFTER_PRESENTS")
        .ok()
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(5000)
});

fn critical_lighting_pipeline(vs: &str, ps: Option<&str>) -> bool {
    [Some(vs), ps].into_iter().flatten().any(|label| {
        let effect = label.split("::").next().unwrap_or("");
        effect == "deferred_lighting"
            || effect == "deferred_lightingMS"
            || effect == "deferred_lightingMS0"
            || effect == "tiled_lighting"
            || effect == "tiled_lightingMS"
            || effect == "tiled_lightingMS0"
            || effect.contains("emissive")
            || (effect == "im" && (label.contains("corona") || label.contains("DistantLights")))
    })
}

#[cfg(test)]
mod lighting_wait_tests {
    #[test]
    fn only_wait_for_lighting_and_emissive_draws() {
        assert!(super::critical_lighting_pipeline(
            "im::VS_Blit",
            Some("deferred_lighting::PS_DeferredLighting")
        ));
        assert!(super::critical_lighting_pipeline(
            "tiled_lightingMS0::VS_Fullscreen",
            None
        ));
        assert!(super::critical_lighting_pipeline(
            "tiled_lightingMS::VS_Fullscreen",
            None
        ));
        assert!(super::critical_lighting_pipeline(
            "im::VS_Blit",
            Some("vehicle_emissive::PS_Deferred")
        ));
        assert!(!super::critical_lighting_pipeline(
            "ped::VS_PedTransformSkinD",
            Some("ped::PS_DeferredPedTexturedC")
        ));
    }
}
const ZERO_VB_SIZE: u64 = 4096;
const OCCLUSION_CAPACITY: u32 = 2048;
const OCCLUSION_VISIBLE_COUNT: u64 = 65536;

// An unavailable query result is unknown, not proof the object is hidden.
// Only a *completed* query that reports zero fragments may cull geometry.
fn occlusion_guest_result(samples: Option<u64>, force_visible: bool) -> u64 {
    if force_visible || samples.is_none_or(|count| count != 0) {
        OCCLUSION_VISIBLE_COUNT
    } else {
        0
    }
}

#[cfg(test)]
mod occlusion_regression_tests {
    use super::*;

    #[test]
    fn missing_occlusion_sample_fails_open_without_disabling_valid_culling() {
        assert_eq!(occlusion_guest_result(None, false), OCCLUSION_VISIBLE_COUNT);
        assert_eq!(
            occlusion_guest_result(Some(42), false),
            OCCLUSION_VISIBLE_COUNT
        );
        assert_eq!(occlusion_guest_result(Some(0), false), 0);
        assert_eq!(
            occlusion_guest_result(Some(0), true),
            OCCLUSION_VISIBLE_COUNT
        );
    }
}
const BG_LIMIT: usize = 48000;
static PERF_DIAGNOSTICS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_PERF_DIAGNOSTICS").as_deref() == Ok("1"));
static FRAME_PHASES: LazyLock<bool> =
    LazyLock::new(|| std::env::var("WGR_FRAME_PHASES").as_deref() == Ok("1"));

#[derive(Default)]
struct FramePhases {
    idle_us: u64,
    upload_us: u64,
    finish_us: u64,
    submit_us: u64,
    acquire_us: u64,
    present_us: u64,
    fence_us: u64,
    completion_us: u64,
    maintenance_us: u64,
    flushes: u64,
}
fn phase_us(start: Option<Instant>) -> u64 {
    start.map_or(0, |t| t.elapsed().as_micros() as u64)
}
// These diagnostics were previously checking the Windows process environment
// on the critical path of *every* draw (often thousands per frame). Read each
// switch once at GPU initialization; all are immutable after process start.
static TEXTURE_DIAGNOSTICS: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("MUGUET_TEXTURE_DIAGNOSTICS").is_some());
static LIGHTING_TRACE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_DIAG_LIGHTING_TRACE").as_deref() == Ok("1"));
static SKIPPED_DRAW_TRACE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_DIAG_SKIPPED_DRAWS").as_deref() == Ok("1"));
static PED_PROBE: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("MUGUET_PED_PROBE").as_deref() == Ok("1") || *TEXTURE_DIAGNOSTICS
});
static PED_GBUFFER_PATH: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| std::env::var_os("MUGUET_PED_GBUFFER_DUMP_PATH").map(PathBuf::from));

fn label_contains_ped(label: &str) -> bool {
    label
        .as_bytes()
        .windows(3)
        .any(|text| text.eq_ignore_ascii_case(b"ped"))
}

#[cfg(test)]
mod hotpath_tests {
    #[test]
    fn ped_shader_classification_is_allocation_free_and_case_insensitive() {
        assert!(super::label_contains_ped("ped::PS_DeferredPedTexturedC"));
        assert!(super::label_contains_ped("PED::PS"));
        assert!(super::label_contains_ped("blendPeDMaterials"));
        assert!(!super::label_contains_ped("deferred_lighting::PS_Screen"));
        assert!(!super::label_contains_ped("pe"));
    }
}
static UNIFORM_CACHE_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_UNIFORM_CACHE").as_deref() != Ok("0"));
static UNIFORM_CACHE_AB: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_UNIFORM_CACHE_AB").as_deref() == Ok("1"));

fn can_stage_ordered_buffer_upload(offset: u64, bytes: u64) -> bool {
    offset.is_multiple_of(4) && bytes.is_multiple_of(4) && bytes <= RING_CHUNK - UBO_WINDOW
}

#[cfg(test)]
mod ordered_buffer_upload_tests {
    use super::*;

    #[test]
    fn stages_regular_updates_only_when_gpu_copy_is_aligned_and_bounded() {
        assert!(can_stage_ordered_buffer_upload(0, 0));
        assert!(can_stage_ordered_buffer_upload(1024, 4096));
        assert!(!can_stage_ordered_buffer_upload(3, 4096));
        assert!(!can_stage_ordered_buffer_upload(1024, 4095));
        assert!(!can_stage_ordered_buffer_upload(0, RING_CHUNK));
    }
}

struct OpcodeCounts([u64; 48]);

impl Default for OpcodeCounts {
    fn default() -> Self {
        Self([0; 48])
    }
}

impl std::ops::Deref for OpcodeCounts {
    type Target = [u64; 48];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for OpcodeCounts {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[derive(Default)]
struct PerfCounters {
    readback_pool_hits: u64,
    readback_pool_misses: u64,
    readback_buffers: u64,
    readback_textures: u64,
    frame_ms: f64,
    max_frame_ms: f64,
    frames: u64,
    submit_ms: f64,
    finish_ms: f64,
    uniform_upload_ms: f64,
    acquire_ms: f64,
    fence_wait_ms: f64,
    bind_group_ms: f64,
    bind_hits: u64,
    local_bind_hits: u64,
    bind_misses: u64,
    bind_trims: u64,
    staged_buffer_updates: u64,
    upload_fallback_flushes: u64,
    uniform_cache_hits: u64,
    uniform_cache_misses: u64,
    uniform_bytes_saved: u64,
    flush_sync: u64,
    flush_destroy: u64,
    flush_texture_upload: u64,
    flush_readback: u64,
    flush_idle_query: u64,
    opcode_ns: OpcodeCounts,
    opcode_calls: OpcodeCounts,
    idle_wait_ns: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct UniformBindingStamp {
    buffer: u32,
    generation: u64,
    version: u64,
    first: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct UniformCacheKey {
    program: u64,
    stage: u32,
    bindings: smallvec::SmallVec<[UniformBindingStamp; 4]>,
}

#[cfg(test)]
mod uniform_cache_key_tests {
    use super::*;

    #[test]
    fn buffer_content_versions_and_recycled_ids_cannot_share_uniform_payloads() {
        let mut key = UniformCacheKey {
            program: 14,
            stage: 1,
            bindings: smallvec::smallvec![UniformBindingStamp {
                buffer: 31,
                generation: 7,
                version: 12,
                first: 4,
            }],
        };
        let before = key.clone();
        key.bindings[0].version += 1;
        assert_ne!(before, key);
        let next = key.clone();
        key.bindings[0].generation += 1;
        assert_ne!(next, key);
        let next = key.clone();
        key.bindings[0].first += 1;
        assert_ne!(next, key);
    }
}

pub struct SurfaceHandoff {
    pub instance: Instance,
    pub surface: Surface<'static>,
    pub window: Arc<winit::window::Window>,
}
pub static SURFACE: Mutex<Option<SurfaceHandoff>> = Mutex::new(None);
pub static STARTED: AtomicBool = AtomicBool::new(false);

pub static OCCLUDED: AtomicBool = AtomicBool::new(false);

pub static SUSPENDED: AtomicBool = AtomicBool::new(false);

pub static PRESENTS: AtomicU64 = AtomicU64::new(0);
pub static SKIPPED_DRAWS: AtomicU64 = AtomicU64::new(0);
pub static PENDING_PIPELINE_DRAWS: AtomicU64 = AtomicU64::new(0);
pub static VALIDATION_ERRORS: AtomicU64 = AtomicU64::new(0);
pub static LIVE_PIPELINES: AtomicU64 = AtomicU64::new(0);

pub fn start(mem: &SharedMemory, ring: u64, size: u64, dbg: u64) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let mem = mem.clone();
    std::thread::Builder::new()
        .name("gpu".into())
        .stack_size(32 << 20)
        .spawn(move || {
            crate::set_interactive_qos();
            let handoff = SURFACE.lock().unwrap().take();
            let mut gpu = match Gpu::new(mem.clone(), ring, size, dbg, handoff) {
                Ok(g) => g,
                Err(e) => {
                    log(&format!("init failed: {e:#}"));
                    std::process::exit(73);
                }
            };
            gpu.run();
        })
        .expect("spawn gpu thread");
}

fn log(s: &str) {
    eprintln!("[wgpu] {s}");
}

// Periodic statistics are informational, not part of GPU ordering. A full
// stderr pipe or a slow process-memory query must not block presentation.
type StatsJob = Box<dyn FnOnce() + Send>;
static STATS_LOG: LazyLock<Option<std::sync::mpsc::SyncSender<StatsJob>>> = LazyLock::new(|| {
    if std::env::var("WGR_ASYNC_STATS").as_deref() == Ok("0") {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<StatsJob>(8);
    std::thread::Builder::new()
        .name("gpu-stats".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                job();
            }
        })
        .ok()
        .map(|_| tx)
});
static DROPPED_STATS: AtomicU64 = AtomicU64::new(0);

fn periodic_stats(job: impl FnOnce() + Send + 'static) {
    if let Some(tx) = &*STATS_LOG {
        if tx
            .try_send(Box::new(move || {
                let dropped = DROPPED_STATS.swap(0, Ordering::Relaxed);
                if dropped != 0 {
                    log(&format!("periodic statistics dropped: {dropped}"));
                }
                job();
            }))
            .is_err()
        {
            DROPPED_STATS.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        job();
    }
}

fn mark_resource_created(generations: &mut Vec<u64>, id: usize) {
    if generations.len() <= id {
        generations.resize(id + 1, 0);
    }
    generations[id] = generations[id].wrapping_add(1).max(1);
}

#[cfg(test)]
mod resource_generation_tests {
    #[test]
    fn recycled_view_and_texture_ids_get_distinct_bind_group_cache_keys() {
        let mut generations = Vec::new();
        super::mark_resource_created(&mut generations, 3);
        super::mark_resource_created(&mut generations, 7);
        let old_key = [3, generations[3], generations[7]];
        // Guest destroys both and recreates them with the same numeric IDs.
        super::mark_resource_created(&mut generations, 3);
        super::mark_resource_created(&mut generations, 7);
        let new_key = [3, generations[3], generations[7]];
        assert_ne!(old_key, new_key);
        assert_eq!(generations[3], 2);
        assert_eq!(generations[7], 2);
    }
}

fn atomic(mem: &SharedMemory, addr: u64) -> &AtomicI32 {
    let (base, _) = mem_base_len(mem);
    unsafe { &*(base.add(addr as usize) as *const AtomicI32) }
}

struct Fmt {
    format: TextureFormat,
    views: Vec<TextureFormat>,
    a8: bool,
    bc: Option<TextureFormat>,
}

static BC_SOFT: AtomicBool = AtomicBool::new(false);
static PACKED_UNORM_TEXTURES: AtomicU64 = AtomicU64::new(0);
static PACKED_BC_COPIES: AtomicU64 = AtomicU64::new(0);
static EAGER_CLEARS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_EAGER_CLEARS").as_deref() == Ok("1"));
static BC1_ASTC: AtomicBool = AtomicBool::new(false);
static F32_HALF: AtomicBool = AtomicBool::new(false);
static CLOUD_SHADOWS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_CLOUD_SHADOWS").map_or(true, |v| v != "0"));
static MEM_STATS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_MEM_STATS").is_ok_and(|v| v != "0"));
static RE_VAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@binding\((\d+)u?\)\s*var(?:<[^>]*>)?\s+(\w+)").unwrap());
static RE_IDENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").unwrap());

fn samplers_paired_with(text: &str, textures: u128) -> u128 {
    let names: HashMap<&str, u32> = RE_VAR
        .captures_iter(text)
        .filter_map(|c| Some((c.get(2)?.as_str(), c[1].parse().ok()?)))
        .collect();
    let mut out = 0u128;
    let idents: Vec<_> = RE_IDENT.find_iter(text).collect();
    for w in idents.windows(2) {
        if text[w[0].end()..w[1].start()].trim() != "," {
            continue;
        }
        let (Some(&t), Some(&smp)) = (names.get(w[0].as_str()), names.get(w[1].as_str())) else {
            continue;
        };
        if t < 128 && textures & (1 << t) != 0 && smp < 128 {
            out |= 1 << smp;
        }
    }
    out
}

fn half_of(f: TextureFormat) -> Option<(TextureFormat, usize)> {
    use TextureFormat as T;
    match f {
        T::R32Float => Some((T::R16Float, 1)),
        T::Rg32Float => Some((T::Rg16Float, 2)),
        T::Rgba32Float => Some((T::Rgba16Float, 4)),
        _ => None,
    }
}

fn f32_to_f16(x: f32) -> u16 {
    let b = x.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = man | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = (m >> shift) as u16;
        let round = (m >> (shift - 1)) & 1;
        return sign | (half + round as u16);
    }
    let half = sign | ((e as u16) << 10) | (man >> 13) as u16;
    half + ((man >> 12) & 1) as u16
}

fn bc_soft_format(f: TextureFormat) -> TextureFormat {
    use TextureFormat as T;
    match f {
        T::Bc1RgbaUnormSrgb | T::Bc2RgbaUnormSrgb | T::Bc3RgbaUnormSrgb | T::Bc7RgbaUnormSrgb => {
            T::Rgba8UnormSrgb
        }
        T::Bc4RUnorm => T::R8Unorm,
        T::Bc5RgUnorm => T::Rg8Unorm,
        T::Bc6hRgbUfloat => T::Rgba16Float,
        _ => T::Rgba8Unorm,
    }
}

fn bc_decode(
    bc: TextureFormat,
    src: &[u8],
    bpr: u32,
    rows: u32,
    layers: u32,
    w: u32,
    h: u32,
) -> (Vec<u8>, u32) {
    static CORES: LazyLock<usize> = LazyLock::new(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
    });
    let px = bc_soft_format(bc).block_copy_size(None).unwrap_or(4) as usize;
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![0u8; w * h * px * layers as usize];
    if out.is_empty() {
        return (out, (w * px) as u32);
    }
    let mut jobs: Vec<(usize, usize, &mut [u8])> = out
        .chunks_mut(w * h * px)
        .enumerate()
        .flat_map(|(l, layer)| {
            layer
                .chunks_mut(4 * w * px)
                .enumerate()
                .map(move |(by, d)| (l, by, d))
        })
        .collect();
    let threads = if w * h * px * layers as usize >= 1 << 20 {
        (*CORES).min(jobs.len())
    } else {
        1
    };
    if threads <= 1 {
        for (l, by, d) in jobs.iter_mut() {
            bc_decode_row(bc, src, bpr, rows, *l, *by, w, px, d);
        }
    } else {
        let n = jobs.len();
        let mut groups: Vec<Vec<(usize, usize, &mut [u8])>> =
            (0..threads).map(|_| Vec::new()).collect();
        for (i, job) in jobs.drain(..).enumerate() {
            groups[i * threads / n].push(job);
        }
        std::thread::scope(|sc| {
            for group in groups {
                sc.spawn(move || {
                    for (l, by, d) in group {
                        bc_decode_row(bc, src, bpr, rows, l, by, w, px, d);
                    }
                });
            }
        });
    }
    (out, (w * px) as u32)
}

#[allow(clippy::too_many_arguments)]
fn bc_decode_row(
    bc: TextureFormat,
    src: &[u8],
    bpr: u32,
    rows: u32,
    l: usize,
    by: usize,
    w: usize,
    px: usize,
    dst: &mut [u8],
) {
    use TextureFormat as T;
    let block = bc.block_copy_size(None).unwrap_or(16) as usize;
    let lines = dst.len() / (w * px);
    let mut tmp = [0u8; 4 * 4 * 8];
    let mut half = [0u16; 4 * 4 * 3];
    for bx in 0..w.div_ceil(4) {
        let o = (l * rows as usize + by) * bpr as usize + bx * block;
        let Some(b) = src.get(o..o + block) else {
            continue;
        };
        match bc {
            T::Bc1RgbaUnorm | T::Bc1RgbaUnormSrgb => bcdec_rs::bc1(b, &mut tmp, 16),
            T::Bc2RgbaUnorm | T::Bc2RgbaUnormSrgb => bcdec_rs::bc2(b, &mut tmp, 16),
            T::Bc3RgbaUnorm | T::Bc3RgbaUnormSrgb => bcdec_rs::bc3(b, &mut tmp, 16),
            T::Bc4RUnorm => bcdec_rs::bc4(b, &mut tmp, 4, false),
            T::Bc5RgUnorm => bcdec_rs::bc5(b, &mut tmp, 8, false),
            T::Bc6hRgbUfloat => {
                bcdec_rs::bc6h_half(b, &mut half, 12, false);
                for i in 0..16 {
                    for c in 0..4 {
                        let v = if c < 3 { half[i * 3 + c] } else { 0x3c00 };
                        tmp[i * 8 + c * 2..i * 8 + c * 2 + 2].copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
            _ => bcdec_rs::bc7(b, &mut tmp, 16),
        }
        for r in 0..lines.min(4) {
            let n = (w - bx * 4).min(4) * px;
            let d = (r * w + bx * 4) * px;
            dst[d..d + n].copy_from_slice(&tmp[r * 4 * px..r * 4 * px + n]);
        }
    }
}

fn map_format(f: u32, bind: u32) -> Fmt {
    use TextureFormat as T;
    let ds = bind & BIND_DS != 0;
    let (format, views, a8) = match f {
        2 => (T::Rgba32Float, vec![], false),
        9 | 10 => (T::Rgba16Float, vec![], false),
        // R16G16B16A16_UNORM: the browser uses rgba16unorm only when
        // texture-formats-tier1 is enabled. wgpu 30 does not expose that
        // optional feature, so rendering to rgba16unorm fails validation.
        // Use float32 and quantize into BC1 words explicitly on GPU during
        // raw-to-BC copies, matching FivePlay's bcPackedUnorm fallback.
        // float16 would irreversibly corrupt the 16-bit compressed words.
        11 => (T::Rgba32Float, vec![], false),
        16 => (T::Rg32Float, vec![], false),
        23 | 24 => (T::Rgb10a2Unorm, vec![], false),
        26 => (T::Rg11b10Ufloat, vec![], false),
        27 | 28 => (T::Rgba8Unorm, vec![T::Rgba8UnormSrgb], false),
        29 => (T::Rgba8UnormSrgb, vec![T::Rgba8Unorm], false),
        90 | 87 | 88 => (T::Bgra8Unorm, vec![T::Bgra8UnormSrgb], false),
        91 => (T::Bgra8UnormSrgb, vec![T::Bgra8Unorm], false),
        33 | 34 | 35 => (T::Rg16Float, vec![], false),
        39 => (
            if ds { T::Depth32Float } else { T::R32Float },
            vec![],
            false,
        ),
        40 => (T::Depth32Float, vec![], false),
        41 => (T::R32Float, vec![], false),
        19 | 20 => (T::Depth32FloatStencil8, vec![], false),
        44 | 45 => (T::Depth24PlusStencil8, vec![], false),
        48 | 49 => (T::Rg8Unorm, vec![], false),
        53 => (
            if ds { T::Depth16Unorm } else { T::R16Float },
            vec![],
            false,
        ),
        55 => (T::Depth16Unorm, vec![], false),
        54 => (T::R16Float, vec![], false),
        60 | 61 => (T::R8Unorm, vec![], false),
        63 => (T::R8Snorm, vec![], false),
        51 => (T::Rg8Snorm, vec![], false),
        31 => (T::Rgba8Snorm, vec![], false),
        67 => (T::Rgb9e5Ufloat, vec![], false),
        65 => (T::Rgba8Unorm, vec![], true),
        56 => (T::Depth16Unorm, vec![], false),
        21 | 22 | 46 | 47 => (T::Depth24PlusStencil8, vec![], false),
        70 | 71 => (T::Bc1RgbaUnorm, vec![T::Bc1RgbaUnormSrgb], false),
        72 => (T::Bc1RgbaUnormSrgb, vec![T::Bc1RgbaUnorm], false),
        73 | 74 => (T::Bc2RgbaUnorm, vec![T::Bc2RgbaUnormSrgb], false),
        75 => (T::Bc2RgbaUnormSrgb, vec![T::Bc2RgbaUnorm], false),
        76 | 77 => (T::Bc3RgbaUnorm, vec![T::Bc3RgbaUnormSrgb], false),
        78 => (T::Bc3RgbaUnormSrgb, vec![T::Bc3RgbaUnorm], false),
        79 | 80 => (T::Bc4RUnorm, vec![], false),
        82 | 83 => (T::Bc5RgUnorm, vec![], false),
        94 | 95 => (T::Bc6hRgbUfloat, vec![], false),
        97 | 98 => (T::Bc7RgbaUnorm, vec![T::Bc7RgbaUnormSrgb], false),
        99 => (T::Bc7RgbaUnormSrgb, vec![T::Bc7RgbaUnorm], false),
        other => {
            log_once(
                &format!("fmt{other}"),
                &format!("no WebGPU format for DXGI {other} (using rgba8unorm)"),
            );
            (T::Rgba8Unorm, vec![], false)
        }
    };
    if format.is_compressed() && BC_SOFT.load(Ordering::Relaxed) {
        return Fmt {
            format: bc_soft_format(format),
            views: views.into_iter().map(bc_soft_format).collect(),
            a8,
            bc: Some(format),
        };
    }
    Fmt {
        format,
        views,
        a8,
        bc: None,
    }
}

fn unpack_rgba16_unorm(
    data: &[u8],
    width: u32,
    height: u32,
    depth: u32,
    bytes_per_row: u32,
    rows_per_image: u32,
) -> Vec<u8> {
    let mut output = vec![0u8; width as usize * height as usize * depth.max(1) as usize * 16];
    let rows = rows_per_image.max(height) as usize;
    for z in 0..depth.max(1) as usize {
        for y in 0..height as usize {
            for x in 0..width as usize {
                for c in 0..4usize {
                    let from = (z * rows + y) * bytes_per_row as usize + x * 8 + c * 2;
                    let value = data
                        .get(from..from + 2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]) as f32 / 65535.0)
                        .unwrap_or(0.0);
                    let to = ((z * height as usize + y) * width as usize + x) * 16 + c * 4;
                    output[to..to + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
    output
}

#[cfg(test)]
mod native_format_parity_tests {
    use super::*;

    #[test]
    fn preserves_bit_exact_head_blend_compressor_target() {
        let packed = map_format(11, BIND_RT);
        assert_eq!(packed.format, TextureFormat::Rgba32Float);
        assert_eq!(texel_bytes(packed.format), 16);
        assert_eq!(block_bytes(TextureFormat::Bc1RgbaUnorm), 8);
        assert_eq!(map_format(10, BIND_RT).format, TextureFormat::Rgba16Float);
    }

    #[test]
    fn roundtrip_all_rgba16_unorm_words_via_float32_without_precision_loss() {
        let input: Vec<u8> = (0..=65535u32)
            .flat_map(|v| (v as u16).to_le_bytes())
            .collect();
        let floats = super::unpack_rgba16_unorm(&input, 16384, 1, 1, 131072, 1);
        for (index, pixel) in floats.chunks_exact(4).enumerate() {
            let v = f32::from_le_bytes(pixel.try_into().unwrap());
            let repacked = (v.clamp(0.0, 1.0) * 65535.0 + 0.5).floor() as u16;
            assert_eq!(repacked, index as u16);
        }
    }
}

fn is_depth(f: TextureFormat) -> bool {
    f.is_depth_stencil_format() || matches!(f, TextureFormat::Stencil8)
}

const STENCIL_PROXY: TextureFormat = TextureFormat::Rg8Uint;

fn has_stencil(f: TextureFormat) -> bool {
    matches!(
        f,
        TextureFormat::Depth24PlusStencil8
            | TextureFormat::Depth32FloatStencil8
            | TextureFormat::Stencil8
    )
}
fn is_bc(f: TextureFormat) -> bool {
    f.is_compressed()
}
fn block_bytes(f: TextureFormat) -> u32 {
    if !is_bc(f) {
        return 0;
    }
    f.block_copy_size(None).unwrap_or(16)
}
fn texel_bytes(f: TextureFormat) -> u32 {
    if is_bc(f) || is_depth(f) {
        return 0;
    }
    f.block_copy_size(None).unwrap_or(0)
}

static LOGGED: LazyLock<Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| Mutex::new(Default::default()));
fn log_once(key: &str, msg: &str) {
    if LOGGED.lock().unwrap().insert(key.to_string()) {
        log(msg);
    }
}

fn cmp(i: u32) -> Option<CompareFunction> {
    use CompareFunction as C;
    Some(match i {
        1 => C::Never,
        2 => C::Less,
        3 => C::Equal,
        4 => C::LessEqual,
        5 => C::Greater,
        6 => C::NotEqual,
        7 => C::GreaterEqual,
        8 => C::Always,
        _ => return None,
    })
}
fn stencil_op(i: u32) -> StencilOperation {
    use StencilOperation as S;
    match i {
        2 => S::Zero,
        3 => S::Replace,
        4 => S::IncrementClamp,
        5 => S::DecrementClamp,
        6 => S::Invert,
        7 => S::IncrementWrap,
        8 => S::DecrementWrap,
        _ => S::Keep,
    }
}
fn blend_factor(i: u32, default: BlendFactor) -> BlendFactor {
    use BlendFactor as B;
    match i {
        1 => B::Zero,
        2 => B::One,
        3 => B::Src,
        4 => B::OneMinusSrc,
        5 => B::SrcAlpha,
        6 => B::OneMinusSrcAlpha,
        7 => B::DstAlpha,
        8 => B::OneMinusDstAlpha,
        9 => B::Dst,
        10 => B::OneMinusDst,
        11 => B::SrcAlphaSaturated,
        14 => B::Constant,
        15 => B::OneMinusConstant,
        16 => B::Src1,
        17 => B::OneMinusSrc1,
        18 => B::Src1Alpha,
        19 => B::OneMinusSrc1Alpha,
        _ => default,
    }
}
fn blend_op(i: u32) -> BlendOperation {
    use BlendOperation as O;
    match i {
        2 => O::Subtract,
        3 => O::ReverseSubtract,
        4 => O::Min,
        5 => O::Max,
        _ => O::Add,
    }
}
fn topology(i: u32) -> (PrimitiveTopology, bool) {
    use PrimitiveTopology as P;
    match i {
        1 => (P::PointList, false),
        2 => (P::LineList, false),
        3 => (P::LineStrip, true),
        5 => (P::TriangleStrip, true),
        _ => (P::TriangleList, false),
    }
}
fn address(i: u32) -> AddressMode {
    match i {
        2 | 5 => AddressMode::MirrorRepeat,
        3 | 4 => AddressMode::ClampToEdge,
        _ => AddressMode::Repeat,
    }
}
fn vertex_format(dxgi: u32) -> Option<VertexFormat> {
    use VertexFormat as V;
    Some(match dxgi {
        2 => V::Float32x4,
        6 => V::Float32x3,
        16 => V::Float32x2,
        41 => V::Float32,
        3 => V::Uint32x4,
        7 => V::Uint32x3,
        17 => V::Uint32x2,
        42 => V::Uint32,
        4 => V::Sint32x4,
        8 => V::Sint32x3,
        18 => V::Sint32x2,
        43 => V::Sint32,
        10 => V::Float16x4,
        34 => V::Float16x2,
        11 => V::Unorm16x4,
        35 => V::Unorm16x2,
        12 => V::Uint16x4,
        36 => V::Uint16x2,
        13 => V::Snorm16x4,
        37 => V::Snorm16x2,
        14 => V::Sint16x4,
        38 => V::Sint16x2,
        28 => V::Unorm8x4,
        30 => V::Uint8x4,
        31 => V::Snorm8x4,
        32 => V::Sint8x4,
        49 => V::Unorm8x2,
        50 => V::Uint8x2,
        51 => V::Snorm8x2,
        52 => V::Sint8x2,
        87 => V::Unorm8x4Bgra,
        24 => V::Unorm10_10_10_2,
        _ => return None,
    })
}
fn wf(w: u32) -> f32 {
    f32::from_bits(w)
}
fn srv_view_key(dim: TextureViewDimension, proxied: bool) -> &'static str {
    use TextureViewDimension as D;
    match (dim, proxied) {
        (D::D1, false) => "D1",
        (D::D1, true) => "D1:p",
        (D::D2, false) => "D2",
        (D::D2, true) => "D2:p",
        (D::D2Array, false) => "D2Array",
        (D::D2Array, true) => "D2Array:p",
        (D::Cube, false) => "Cube",
        (D::Cube, true) => "Cube:p",
        (D::CubeArray, false) => "CubeArray",
        (D::CubeArray, true) => "CubeArray:p",
        (D::D3, false) => "D3",
        (D::D3, true) => "D3:p",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Uniform,
    Storage,
    ReadOnlyStorage,
    Sampler,
    SamplerCmp,
    Texture,
    StorageTexture,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sample {
    Float,
    Uint,
    Sint,
    Depth,
    Unfilterable,
}

#[derive(Clone, Debug)]
struct Binding {
    group: u32,
    binding: u32,
    name: String,
    kind: Kind,
    dim: TextureViewDimension,
    sample: Sample,
    ms: bool,
    format: Option<TextureFormat>,
    format_name: String,
    access: StorageTextureAccess,
}
struct Info {
    bindings: Vec<Binding>,
    outputs: Vec<u32>,
}

static RE_DECL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"@group\((\d+)u?\)\s*@binding\((\d+)u?\)\s*var(?:<([^>]*)>)?\s+(\w+)\s*:\s*([^;]+);",
    )
    .unwrap()
});
static RE_TEXTYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^texture_(\w+?)(?:<([^>]*)>)?$").unwrap());
static RE_FRAG_SIG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"@fragment\s*fn\s+main\s*\((?:[^()]|\([^)]*\))*\)\s*->\s*([^{]+)\{").unwrap()
});
static RE_LOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@location\((\d+)u?\)").unwrap());
static RE_UNIFORM_DECL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"@group\((\d+)u?\)\s*@binding\((\d+)u?\)\s*var<uniform>\s+(\w+)\s*:\s*(\w+)\s*;")
        .unwrap()
});
static RE_MATRIX_COLUMNS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"mat(\d)x\d(?:<[^>]+>|[a-z]+)?").unwrap());
static RE_FIRST_FN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n(?:@\w+|fn)\s").unwrap());
static RE_FLAT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@location\((\d+)u?\)\s*@interpolate\(flat[^)]*\)").unwrap());
static RE_VS_LOC_MEMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@location\((\d+)u\)(\s*\n\s*\w+\s*:)").unwrap());
static RE_VS_MAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@vertex\s*fn\s+main\s*\([\s\S]*?\)\s*->\s*(\w+)\s*\{").unwrap());
// Null D3D input layouts are valid for procedural vertices. Accept only
// scalar builtin arguments; never infer missing vertex attributes from a
// shader name or from an empty D3D signature alone.
static RE_PROCEDURAL_VS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"@vertex\s*fn\s+main\s*\(\s*(?:@builtin\(\s*(?:vertex_index|instance_index)\s*\)\s*\w+\s*:\s*u32\s*,?\s*)*\)\s*->"
).unwrap()
});

#[cfg(test)]
#[test]
fn procedural_vertex_entry_rejects_attribute_and_struct_inputs() {
    assert!(RE_PROCEDURAL_VS
        .is_match("@vertex\nfn main(@builtin(vertex_index) index : u32) -> Output {"));
    assert!(RE_PROCEDURAL_VS.is_match(
        "@vertex fn main(@builtin(vertex_index) v:u32, @builtin(instance_index) i:u32) -> Output {"
    ));
    assert!(!RE_PROCEDURAL_VS.is_match("@vertex fn main(@location(0) p:vec3f) -> Output {"));
    assert!(!RE_PROCEDURAL_VS.is_match("@vertex fn main(input:VertexInput) -> Output {"));
}
static RE_PS_MAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(@fragment\s*fn\s+main\s*\()([\s\S]*?)(\)\s*->)").unwrap());

/// Mirror the browser port's clip-plane fallback on wgpu adapters without
/// CLIP_DISTANCES (notably the DX12 adapter of this Windows configuration).
/// The translated vertex WGSL uses plain register names in its return struct.
fn lower_clip_distances(source: &str) -> Option<(String, Vec<u32>)> {
    static ENABLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^\s*enable\s+clip_distances\s*;\s*").unwrap());
    static MAIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)@vertex\s+fn\s+main\s*\(.*?\)\s*->\s*(\w+)\s*\{").unwrap()
    });
    static CLIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"@builtin\(clip_distances\)\s*(\w+)\s*:\s*array<f32,\s*(\d+)u?>\s*,").unwrap()
    });
    static FIELDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:@\w+\([^)]*\)\s*)*(\w+)\s*:\s*(?:array<[^>]*>|[^,]+),").unwrap()
    });
    let clean = ENABLE.replace_all(source, "").into_owned();
    if !clean.contains("@builtin(clip_distances)") {
        return Some((clean, Vec::new()));
    }
    let output = MAIN.captures(&clean)?.get(1)?.as_str().to_owned();
    let struct_re = Regex::new(&format!(
        r"struct\s+{}\s*\{{([^}}]*)\}}",
        regex::escape(&output)
    ))
    .ok()?;
    let struct_capture = struct_re.captures(&clean)?;
    let original_decl = struct_capture.get(0)?.as_str();
    let body = struct_capture.get(1)?.as_str();
    let field = CLIP.captures(body)?;
    let field_text = field.get(0)?.as_str();
    let name = field.get(1)?.as_str();
    let count = field.get(2)?.as_str().parse::<usize>().ok()?;
    if !(1..=8).contains(&count) {
        return None;
    }
    let names: Vec<_> = FIELDS
        .captures_iter(body)
        .filter_map(|m| m.get(1).map(|s| s.as_str().to_owned()))
        .collect();
    let index = names.iter().position(|n| n == name)?;
    let locations: Vec<u32> = (0..count.div_ceil(4)).map(|i| 32 + i as u32).collect();
    let replacement = locations
        .iter()
        .enumerate()
        .map(|(i, loc)| format!("@location({loc}u) gtaClip{i}: vec4<f32>,"))
        .collect::<Vec<_>>()
        .join("\n");
    let new_decl = original_decl.replace(field_text, &replacement);
    let rewritten = clean.replacen(original_decl, &new_decl, 1);
    let ctor_re = Regex::new(&format!(
        r"(?s)return\s+{}\s*\(([^;]*)\)\s*;",
        regex::escape(&output)
    ))
    .ok()?;
    let constructor = ctor_re.captures(&rewritten)?;
    let original_return = constructor.get(0)?.as_str();
    let mut args: Vec<String> = constructor
        .get(1)?
        .as_str()
        .split(',')
        .map(|arg| arg.trim().to_owned())
        .collect();
    if args.len() != names.len() {
        return None;
    }
    let clip_array = args.get(index)?.clone();
    let vectors: Vec<String> = locations
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let components = (0..4)
                .map(|j| {
                    let at = i * 4 + j;
                    if at < count {
                        format!("{clip_array}[{at}u]")
                    } else {
                        "1.0f".to_owned()
                    }
                })
                .collect::<Vec<_>>();
            format!("vec4<f32>({})", components.join(", "))
        })
        .collect();
    args.splice(index..=index, vectors);
    let new_return = format!("return {output}({});", args.join(", "));
    Some((
        rewritten.replacen(original_return, &new_return, 1),
        locations,
    ))
}

fn clip_fragment(source: &str, locations: &[u32]) -> Option<String> {
    if locations.is_empty() {
        return Some(source.to_owned());
    }
    let parameters = locations
        .iter()
        .enumerate()
        .map(|(i, loc)| format!("@location({loc}u) gtaClip{i}: vec4<f32>"))
        .collect::<Vec<_>>()
        .join(", ");
    let test = locations
        .iter()
        .enumerate()
        .map(|(i, _)| format!("any(gtaClip{i} < vec4<f32>(0.0f))"))
        .collect::<Vec<_>>()
        .join(" || ");
    let body = format!("if ({test}) {{ discard; }}");
    if source.is_empty() {
        return Some(format!("@fragment fn main({parameters}) {{ {body} }}"));
    }
    static FRAGMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)(@fragment\s+fn\s+main\s*\()(.*?)(\)\s*->\s*(?:@\w+\([^)]*\)\s*)*\w+(?:<[^>]*>)?\s*\{)").unwrap()
    });
    let fragment = FRAGMENT.captures(source)?;
    let original = fragment.get(0)?.as_str();
    let preceding = fragment.get(2)?.as_str();
    let modified = format!(
        "{}{}{}{}\n {body}\n",
        fragment.get(1)?.as_str(),
        preceding,
        if preceding.trim().is_empty() {
            ""
        } else {
            ", "
        },
        format!("{parameters}{}", fragment.get(3)?.as_str())
    );
    Some(source.replacen(original, &modified, 1))
}

#[cfg(test)]
mod clip_compat_tests {
    #[test]
    fn rewrites_vertex_clip_array_and_fragment_discard_for_dx12() {
        let vertex = "enable clip_distances;\nstruct VSOut {
            @builtin(position) pos: vec4<f32>,
            @builtin(clip_distances) clip: array<f32, 4u>,
            @location(0u) uv: vec4<f32>,
        }
        @vertex fn main(@location(0u) pos: vec4<f32>) -> VSOut {
            return VSOut(o0, o12, o1);
        }";
        let (result, locations) = super::lower_clip_distances(vertex).unwrap();
        assert_eq!(locations, vec![32]);
        assert!(!result.contains("enable clip_distances"));
        assert!(!result.contains("@builtin(clip_distances)"));
        assert!(result.contains("@location(32u) gtaClip0"));
        assert!(result.contains("o12[0u]"));
        let fragment = super::clip_fragment(
            "@fragment fn main(@location(0u) uv: vec4<f32>) -> @location(0u) vec4<f32> { return uv; }",
            &locations,
        ).unwrap();
        assert!(fragment.contains("gtaClip0"));
        assert!(fragment.contains("discard"));
        let depth = super::clip_fragment("", &locations).unwrap();
        assert!(depth.contains("@fragment fn main"));
        assert!(depth.contains("discard"));
    }
}
static RE_MAIN_INNER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\n\s*main_inner\([^;]*\);)").unwrap());

fn view_dim(name: &str) -> TextureViewDimension {
    match name {
        "2d_array" | "2d-array" => TextureViewDimension::D2Array,
        "3d" => TextureViewDimension::D3,
        "cube" => TextureViewDimension::Cube,
        "cube_array" | "cube-array" => TextureViewDimension::CubeArray,
        "1d" => TextureViewDimension::D1,
        _ => TextureViewDimension::D2,
    }
}

fn wgsl_storage_format(name: &str) -> Option<TextureFormat> {
    use TextureFormat as T;
    Some(match name {
        "rgba8unorm" => T::Rgba8Unorm,
        "rgba8snorm" => T::Rgba8Snorm,
        "rgba8uint" => T::Rgba8Uint,
        "rgba8sint" => T::Rgba8Sint,
        "bgra8unorm" => T::Bgra8Unorm,
        "rgba16uint" => T::Rgba16Uint,
        "rgba16sint" => T::Rgba16Sint,
        "rgba16float" => T::Rgba16Float,
        "r32uint" => T::R32Uint,
        "r32sint" => T::R32Sint,
        "r32float" => T::R32Float,
        "rg32uint" => T::Rg32Uint,
        "rg32sint" => T::Rg32Sint,
        "rg32float" => T::Rg32Float,
        "rgba32uint" => T::Rgba32Uint,
        "rgba32sint" => T::Rgba32Sint,
        "rgba32float" => T::Rgba32Float,
        "r8unorm" => T::R8Unorm,
        "rg8unorm" => T::Rg8Unorm,
        "r16float" => T::R16Float,
        "rg16float" => T::Rg16Float,
        "rgb10a2unorm" => T::Rgb10a2Unorm,
        "rg11b10ufloat" => T::Rg11b10Ufloat,
        "r16uint" => T::R16Uint,
        "rg16uint" => T::Rg16Uint,
        _ => return None,
    })
}
fn wgsl_format_name(f: TextureFormat) -> Option<&'static str> {
    use TextureFormat as T;
    Some(match f {
        T::Rgba8Unorm => "rgba8unorm",
        T::Rgba8Snorm => "rgba8snorm",
        T::Rgba8Uint => "rgba8uint",
        T::Rgba8Sint => "rgba8sint",
        T::Bgra8Unorm => "bgra8unorm",
        T::Rgba16Uint => "rgba16uint",
        T::Rgba16Sint => "rgba16sint",
        T::Rgba16Float => "rgba16float",
        T::R32Uint => "r32uint",
        T::R32Sint => "r32sint",
        T::R32Float => "r32float",
        T::Rg32Uint => "rg32uint",
        T::Rg32Sint => "rg32sint",
        T::Rg32Float => "rg32float",
        T::Rgba32Uint => "rgba32uint",
        T::Rgba32Sint => "rgba32sint",
        T::Rgba32Float => "rgba32float",
        T::R8Unorm => "r8unorm",
        T::Rg8Unorm => "rg8unorm",
        T::R16Float => "r16float",
        T::Rg16Float => "rg16float",
        T::Rgb10a2Unorm => "rgb10a2unorm",
        T::Rg11b10Ufloat => "rg11b10ufloat",
        _ => return None,
    })
}

fn parse_wgsl(text: &str) -> Info {
    let mut bindings = Vec::new();
    for m in RE_DECL.captures_iter(text) {
        let group: u32 = m[1].parse().unwrap_or(0);
        let binding: u32 = m[2].parse().unwrap_or(0);
        let space: String = m
            .get(3)
            .map(|x| x.as_str())
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let ty = m[5].trim().to_string();
        let mut b = Binding {
            group,
            binding,
            name: m[4].to_string(),
            kind: Kind::Texture,
            dim: TextureViewDimension::D2,
            sample: Sample::Float,
            ms: false,
            format: None,
            format_name: String::new(),
            access: StorageTextureAccess::WriteOnly,
        };
        if space == "uniform" {
            b.kind = Kind::Uniform;
        } else if space.starts_with("storage") {
            b.kind = if space.contains("read_write") {
                Kind::Storage
            } else {
                Kind::ReadOnlyStorage
            };
        } else if ty == "sampler" {
            b.kind = Kind::Sampler;
        } else if ty == "sampler_comparison" {
            b.kind = Kind::SamplerCmp;
        } else {
            let (name, arg) = match RE_TEXTYPE.captures(&ty) {
                Some(t) => (
                    t[1].to_string(),
                    t.get(2)
                        .map(|x| x.as_str().to_string())
                        .unwrap_or_else(|| "f32".into()),
                ),
                None => ("2d".to_string(), "f32".to_string()),
            };
            if let Some(d) = name.strip_prefix("storage_") {
                b.kind = Kind::StorageTexture;
                b.dim = view_dim(d);
                b.format_name = arg.split(',').next().unwrap_or("").trim().to_string();
                b.format = wgsl_storage_format(&b.format_name);
                b.access = if arg.contains("read_write") {
                    StorageTextureAccess::ReadWrite
                } else if arg.contains("read") {
                    StorageTextureAccess::ReadOnly
                } else {
                    StorageTextureAccess::WriteOnly
                };
            } else if let Some(d) = name.strip_prefix("depth_") {
                b.dim = view_dim(d.strip_prefix("multisampled_").unwrap_or(d));
                b.sample = Sample::Depth;
                b.ms = d.starts_with("multisampled");
            } else if name.starts_with("multisampled_") {
                b.dim = TextureViewDimension::D2;
                b.ms = true;
                b.sample = Sample::Unfilterable;
            } else {
                b.dim = view_dim(&name);
                b.sample = match arg.as_str() {
                    "u32" => Sample::Uint,
                    "i32" => Sample::Sint,
                    _ => Sample::Float,
                };
            }
        }
        bindings.push(b);
    }
    let mut outputs = Vec::new();
    if let Some(sig) = RE_FRAG_SIG.captures(text) {
        let r = sig[1].trim();
        if let Some(l) = RE_LOC.captures(r) {
            outputs.push(l[1].parse().unwrap_or(0));
        } else if let Ok(st) =
            Regex::new(&format!(r"struct\s+{}\s*\{{([^}}]*)\}}", regex::escape(r)))
        {
            if let Some(s) = st.captures(text) {
                for m in RE_LOC.captures_iter(&s[1]) {
                    outputs.push(m[1].parse().unwrap_or(0));
                }
            }
        }
    }
    Info { bindings, outputs }
}

struct PackMember {
    binding: u32,
    size: u64,
    offset: u64,
}
struct Pack {
    members: Vec<PackMember>,
    size: u64,
    layout_id: u64,
}

static SHARED_UNIFORM_LAYOUTS: LazyLock<bool> = LazyLock::new(|| {
    renderer_switch(
        std::env::var("WGR_SHARED_UNIFORM_LAYOUTS").ok().as_deref(),
        true,
    )
});

fn intern_uniform_layout(layouts: &mut FxHashMap<Vec<(u32, u64, u64)>, u64>, pack: &Pack) -> u64 {
    // Exact structural equality, not just a hash fingerprint. A layout ID
    // identifies the entire byte-copy recipe including each source slot.
    let key = pack
        .members
        .iter()
        .map(|m| (m.binding, m.offset, m.size))
        .collect::<Vec<_>>();
    let next = layouts.len() as u64 + 1;
    *layouts.entry(key).or_insert(next)
}

/// WGSL struct fields are comma-separated (some legacy translated shaders
/// use semicolons). Commas *inside* generics, as in array<vec4<f32>, 22u>,
/// are not field separators. A previous split(';') silently packed that array
/// as one 16-byte register, causing thousands of GPU validation errors.
fn uniform_registers(body: &str) -> u64 {
    let mut fields = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, ch) in body.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' | ';' if depth == 0 => {
                fields.push(&body[start..i]);
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    fields.push(&body[start..]);
    fields
        .iter()
        .filter_map(|field| field.split_once(':').map(|(_, ty)| ty.trim()))
        .map(uniform_type_registers)
        .sum::<u64>()
        .max(1)
}

fn uniform_type_registers(ty: &str) -> u64 {
    if let Some(inner) = ty.strip_prefix("array<").and_then(|s| s.strip_suffix('>')) {
        let mut depth = 0i32;
        for (i, ch) in inner.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => depth -= 1,
                ',' if depth == 0 => {
                    let length = inner[i + 1..].trim().trim_end_matches('u');
                    if let Ok(n) = length.parse::<u64>() {
                        return n.saturating_mul(uniform_type_registers(inner[..i].trim()));
                    }
                }
                _ => {}
            }
        }
    }
    RE_MATRIX_COLUMNS
        .captures(ty)
        .and_then(|matrix| matrix[1].parse::<u64>().ok())
        .unwrap_or(1)
}

#[cfg(test)]
mod uniform_tests {
    use super::*;

    #[test]
    fn shared_layout_identity_requires_exact_copy_recipe() {
        let mut layouts = FxHashMap::default();
        let mut pack = Pack {
            members: vec![PackMember {
                binding: 2,
                offset: 0,
                size: 32,
            }],
            size: 32,
            layout_id: 0,
        };
        let id = intern_uniform_layout(&mut layouts, &pack);
        assert_eq!(id, intern_uniform_layout(&mut layouts, &pack));
        pack.members[0].binding = 3;
        assert_ne!(id, intern_uniform_layout(&mut layouts, &pack));
        pack.members[0].binding = 2;
        pack.members[0].size = 16;
        assert_ne!(id, intern_uniform_layout(&mut layouts, &pack));
        pack.members[0].size = 32;
        pack.members[0].offset = 16;
        assert_ne!(id, intern_uniform_layout(&mut layouts, &pack));
    }

    #[test]
    fn retains_every_ped_material_register() {
        let body = "base: vec4f; tint: array<vec4f, 6>; transform: mat4x4f;";
        assert_eq!(uniform_registers(body), 11);
    }

    #[test]
    fn wgsl_comma_separated_uniform_array_gets_full_gpu_binding_size() {
        // Previous code returned two 16-byte registers (32 B) for a shader
        // whose GPU validation expects 22 registers (352 B).
        let body = "values: array<vec4<f32>, 20u>, base: vec4<f32>, tint: vec4<f32>,";
        assert_eq!(uniform_registers(body), 22);
        assert_eq!(uniform_registers(body) * 16, 352);
    }

    #[test]
    fn nested_generic_arrays_and_matrices_keep_correct_register_counts() {
        assert_eq!(
            uniform_registers("first: array<vec4<f32>, 3u>, second: mat4x4<f32>, last: vec4<f32>,"),
            8
        );
        assert_eq!(
            uniform_registers("matrix_bank: array<mat4x4<f32>, 3u>, x: vec4f;"),
            13
        );
        assert_eq!(
            uniform_registers("nested: array<array<vec4<f32>, 2u>, 3u>,"),
            6
        );
    }
}

fn pack_uniforms(text: &str) -> (String, Option<Pack>) {
    struct M {
        binding: u32,
        name: String,
        ty: String,
        size: u64,
    }
    let mut members: Vec<M> = Vec::new();
    let mut group = 0;
    let out = RE_UNIFORM_DECL.replace_all(text, |c: &regex::Captures| {
        let b: u32 = c[2].parse().unwrap_or(0);
        if b == 15 {
            return c[0].to_string();
        }
        group = c[1].parse().unwrap_or(0);
        let ty = c[4].to_string();
        let size = Regex::new(&format!(
            r"struct\s+{}\s*\{{([^}}]*)\}}",
            regex::escape(&ty)
        ))
        .ok()
        .and_then(|st| st.captures(text).map(|s| s[1].to_string()))
        .map(|body| uniform_registers(&body) * 16)
        .unwrap_or(16);
        members.push(M {
            binding: b,
            name: c[3].to_string(),
            ty,
            size,
        });
        String::new()
    });
    if members.is_empty() {
        return (text.to_string(), None);
    }
    let mut out = out.into_owned();
    members.sort_by_key(|m| m.binding);
    let mut off = 0;
    let mut pm = Vec::new();
    for m in &members {
        pm.push(PackMember {
            binding: m.binding,
            size: m.size,
            offset: off,
        });
        off += m.size;
    }
    for m in &members {
        let re = Regex::new(&format!(r"\b{}\b", regex::escape(&m.name))).unwrap();
        out = re
            .replace_all(&out, format!("cbpack_v.{}", m.name).as_str())
            .into_owned();
    }
    let st = format!(
        "struct cbpack_t {{\n{}\n}}\n@group({}u) @binding(0u) var<uniform> cbpack_v : cbpack_t;\n",
        members
            .iter()
            .map(|m| format!("  {} : {},", m.name, m.ty))
            .collect::<Vec<_>>()
            .join("\n"),
        group
    );
    let out = match RE_FIRST_FN.find(&out) {
        Some(at) => format!("{}\n{}{}", &out[..at.start()], st, &out[at.start()..]),
        None => out + &st,
    };
    (
        out,
        Some(Pack {
            members: pm,
            size: off,
            layout_id: 0,
        }),
    )
}

/// An explicitly opt-in parity probe for the GTA deferred ped pass: force
/// magenta albedo into RT0, preserving the other three G-buffer outputs.
/// If the final character remains black, the defect is downstream from
/// diffuse texture sampling, in the G-buffer/lighting/compositing path.
fn debug_ped_gbuffer_albedo(source: &str) -> Option<String> {
    static PED_RETURN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"return\s+(\w+)\(o0,\s*o1,\s*o2,\s*o3\);").unwrap());
    let matches: Vec<_> = PED_RETURN.captures_iter(source).collect();
    let last = matches.last()?;
    let entire = last.get(0)?.as_str();
    let name = last.get(1)?.as_str();
    let replacement = format!("return {name}(vec4<f32>(1.0f, 0.0f, 1.0f, 1.0f), o1, o2, o3);");
    Some(source.replacen(entire, &replacement, 1))
}

#[cfg(test)]
mod ped_gbuffer_diagnostic_tests {
    #[test]
    fn only_replaces_ped_albedo_not_other_targets() {
        let source = "@fragment fn main() -> F { main_inner(); return F(o0, o1, o2, o3); }";
        let out = super::debug_ped_gbuffer_albedo(source).unwrap();
        assert!(out.contains("vec4<f32>(1.0f, 0.0f, 1.0f, 1.0f)"));
        assert!(out.contains(", o1, o2, o3);"));
        assert_eq!(
            super::debug_ped_gbuffer_albedo("@fragment fn main() {}"),
            None
        );
    }
}

fn vs_output_struct(text: &str) -> Option<Regex> {
    let m = RE_VS_MAIN.captures(text)?;
    Regex::new(&format!(
        r"(struct\s+{}\s*\{{)([^}}]*)(\}})",
        regex::escape(&m[1])
    ))
    .ok()
}
fn locations_in(text: &str, vs: bool) -> Vec<u32> {
    let body = if vs {
        vs_output_struct(text)
            .and_then(|re| re.captures(text).map(|m| m[2].to_string()))
            .unwrap_or_default()
    } else {
        RE_PS_MAIN
            .captures(text)
            .map(|m| m[2].to_string())
            .unwrap_or_default()
    };
    RE_LOC
        .captures_iter(&body)
        .filter_map(|x| x[1].parse().ok())
        .collect()
}
fn remap_locations(text: &str, vs: bool, map: &HashMap<u32, u32>) -> String {
    let swap = |s: &str| -> String {
        RE_LOC_U
            .replace_all(s, |c: &regex::Captures| {
                let n: u32 = c[1].parse().unwrap_or(0);
                match map.get(&n) {
                    Some(t) => format!("@location({}{})", t, &c[2]),
                    None => c[0].to_string(),
                }
            })
            .into_owned()
    };
    let re = if vs {
        vs_output_struct(text)
    } else {
        Some(RE_PS_MAIN.clone())
    };
    match re {
        Some(re) => re
            .replace(text, |c: &regex::Captures| {
                format!("{}{}{}", &c[1], swap(&c[2]), &c[3])
            })
            .into_owned(),
        None => text.to_string(),
    }
}
static RE_LOC_U: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@location\((\d+)(u?)\)").unwrap());

#[derive(Clone, Copy)]
struct TexDesc {
    w: u32,
    h: u32,
    d: u32,
    mips: u32,
    samples: u32,
    dim: TextureDimension,
    skip: u32,
}
struct Proxy {
    tex: Texture,
    format: TextureFormat,
    dirty: bool,
    passes: Vec<(TextureView, BindGroup)>,
}
struct Tex {
    tex: Texture,
    desc: TexDesc,
    format: TextureFormat,
    views: HashMap<(TextureFormat, u32, u32), TextureView>,
    a8: bool,
    /// The guest requested DXGI 11 (RGBA16_UNORM) but the wgpu 30 backend
    /// renders to RGBA32_FLOAT. BC1 block copies must explicitly quantize.
    packed_unorm: bool,
    bc: Option<TextureFormat>,
    half: usize,
    enc: u64,
    in_bg: bool,
    // Most textures never need a proxy. Keep the rare payload out of every
    // texture and every other variant of Obj stored in the resource table.
    proxy_depth: Option<Box<Proxy>>,
    proxy_stencil: Option<Box<Proxy>>,
    proxy_fdepth: Option<Box<Proxy>>,
    proxy_half: Option<Box<Proxy>>,
    blit_bg: Option<BindGroup>,
    mip_passes: Option<Vec<(TextureView, BindGroup)>>,
    astc: bool,
    /// Writes observed by the host: uploads, clears, copies and render passes.
    writes: u32,
    /// First uploaded bytes for tiny textures, to tell "black placeholder"
    /// apart from "never received data".
    first_bytes: Option<Vec<u8>>,
}
struct Buf {
    size: u64,
    stride: u32,
    gpu: Option<Buffer>,
    bytes: u64,
    shadow: Option<Vec<u8>>,
    version: u64,
    enc: u64,
    in_bg: bool,
    counter: Option<Buffer>,
}
#[derive(Clone, Copy)]
struct SigEl {
    sem: u32,
    idx: u32,
    reg: u32,
}
struct ShaderObj {
    stage: u32,
    hash: String,
    sig: Vec<SigEl>,
    program: Option<Rc<Program>>,
}
struct Program {
    module: ShaderModule,
    info: Info,
    consts: Option<Buffer>,
    pack: Option<Pack>,
    text: String,
    flat: Vec<u32>,
    group_bindings: BTreeMap<u32, Vec<Binding>>,
    // Negative scans are safe only while the SRVs and their parents have
    // the same identity. Positive scans must refresh dirty proxies.
    depth_scan: std::cell::Cell<[Option<(u64, u64)>; 3]>,
    local_bg: RefCell<[Option<Box<LocalBg>>; 3]>,
    variants: RefCell<HashMap<String, Option<ShaderModule>>>,
    label: String,
    uid: u64,
    stable: u64,
    hash: String,
    vid: bool,
    iid: bool,
    procedural_vertices: bool,
    out_locs: Vec<u32>,
    in_locs: Vec<u32>,
    clip: bool,
    clip_locs: Vec<u32>,
}

// One recent binding set per shader/stage, with no additional GPU handles.
// The global cache remains the sole owner of reusable bind groups.
struct LocalBg {
    layout: u64,
    group: u32,
    mask: (u128, u128),
    key: smallvec::SmallVec<[u64; 40]>,
    uniform_chunk: Option<u64>,
    textures: smallvec::SmallVec<[(usize, u32, u64, u32, u64); 8]>,
    samplers: smallvec::SmallVec<[(usize, u32, u64); 8]>,
    validated: std::cell::Cell<(u64, u64, u64)>,
}

static LOCAL_BG_CACHE: LazyLock<bool> =
    LazyLock::new(|| renderer_switch(std::env::var("WGR_LOCAL_BIND_CACHE").ok().as_deref(), true));
static LOCAL_BG_EPOCHS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("WGR_LOCAL_BIND_EPOCHS").as_deref() == Ok("1"));
static ENCODER_WORKERS: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("WGR_ENCODER_WORKERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| (2..=8).contains(n))
        .unwrap_or_else(|| default_encoder_workers(*LOGICAL_CPUS))
});
static ENCODER_BATCH_PASSES: LazyLock<u64> = LazyLock::new(|| {
    std::env::var("WGR_ENCODER_BATCH_PASSES")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| (8..=128).contains(n))
        .unwrap_or(16)
});
static ENCODER_BATCH_DRAWS: LazyLock<u64> = LazyLock::new(|| {
    std::env::var("WGR_ENCODER_BATCH_DRAWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| (64..=2048).contains(n))
        .unwrap_or(u64::MAX)
});
// Explosion-heavy frames may exceed the historical two batches per worker.
// Allow bounded extra batches without increasing the number of worker threads.
static ENCODER_MAX_BATCHES: LazyLock<usize> = LazyLock::new(|| {
    encoder_max_batches(
        std::env::var("WGR_ENCODER_MAX_BATCHES").ok().as_deref(),
        *ENCODER_WORKERS,
    )
});
fn encoder_max_batches(value: Option<&str>, workers: usize) -> usize {
    value
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| (2..=64).contains(n))
        .unwrap_or(workers * 2)
}
static EARLY_ENCODER_FINISH: LazyLock<bool> =
    LazyLock::new(|| std::env::var("WGR_EARLY_ENCODER_FINISH").as_deref() == Ok("1"));

fn encoder_batch_full(passes: u64, draws: u64, pass_limit: u64, draw_limit: u64) -> bool {
    passes >= pass_limit || draws >= draw_limit
}

#[cfg(test)]
#[test]
fn encoder_batches_split_on_either_work_limit() {
    assert!(!encoder_batch_full(15, 255, 16, 256));
    assert!(encoder_batch_full(16, 1, 16, 256));
    assert!(encoder_batch_full(1, 256, 16, 256));
    assert!(!encoder_batch_full(1, 256, 16, u64::MAX));
    assert_eq!(encoder_max_batches(None, 6), 12);
    assert_eq!(encoder_max_batches(Some("36"), 6), 36);
    assert_eq!(encoder_max_batches(Some("0"), 6), 12);
    assert_eq!(encoder_max_batches(Some("65"), 6), 12);
}
#[derive(Clone, Copy)]
struct El {
    sem: u32,
    idx: u32,
    fmt: u32,
    slot: u32,
    offset: u32,
    cls: u32,
}
struct LayoutObj {
    els: Vec<El>,
    slots: Vec<(u32, u32)>,
    stable: u64,
}
struct StateObj {
    words: Vec<u32>,
    sampler: Option<Sampler>,
    stable: u64,
}

fn stable_hash<T: std::hash::Hash>(t: &T) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}
fn layout_stable(els: &[El], slots: &[(u32, u32)]) -> u64 {
    stable_hash(&(
        els.iter()
            .map(|e| [e.sem, e.idx, e.fmt, e.slot, e.offset, e.cls])
            .collect::<Vec<_>>(),
        slots,
    ))
}
struct ViewObj {
    res: u32,
    is_buf: bool,
    fmt: u32,
    vdim: u32,
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    views: HashMap<String, TextureView>,
}
struct QueryObj {
    qtype: u32,
    addr: u64,
    slots: Vec<u32>,
    skipped_draw: bool,
}

enum Obj {
    Tex(Tex),
    Buf(Buf),
    Shader(ShaderObj),
    Layout(Rc<LayoutObj>),
    State(Rc<StateObj>),
    Srv(ViewObj),
    Uav(ViewObj),
    Query(QueryObj),
}

#[cfg(test)]
#[test]
fn resource_metadata_keeps_optional_proxies_out_of_line() {
    use std::mem::size_of;
    assert_eq!(size_of::<Option<Box<Proxy>>>(), size_of::<usize>());
    assert!(size_of::<Obj>() < 512);
    println!(
        "resource metadata: Obj={} Tex={} Proxy={} bytes",
        size_of::<Obj>(),
        size_of::<Tex>(),
        size_of::<Proxy>()
    );
}

#[derive(Clone, Copy, Default)]
struct Vb {
    buf: u32,
    stride: u32,
    offset: u32,
}
#[derive(Clone, Copy, Default)]
struct Cb {
    buf: u32,
    first: u32,
}
#[derive(Clone, Copy, Default, PartialEq)]
struct Rt {
    tex: u32,
    mip: u32,
    slice: u32,
    fmt: u32,
}
#[derive(Clone, Copy, Default, PartialEq)]
struct Ds {
    tex: u32,
    mip: u32,
    slice: u32,
    fmt: u32,
    flags: u32,
}

struct State {
    shader: [u32; 3],
    layout: u32,
    topo: u32,
    vb: [Vb; 16],
    ib: (u32, u32, u32),
    cb: [[Cb; 16]; 3],
    srv: [[u32; 128]; 3],
    uav: [[u32; 8]; 3],
    smp: [[u32; 16]; 3],
    rt: [Rt; 8],
    ds: Ds,
    blend: (u32, [f64; 4]),
    dss: (u32, u32),
    rs: u32,
    viewports: smallvec::SmallVec<[[f32; 6]; 2]>,
    scissors: smallvec::SmallVec<[[u32; 4]; 2]>,
}
impl State {
    fn new() -> Self {
        State {
            shader: [0; 3],
            layout: 0,
            topo: 4,
            vb: [Vb::default(); 16],
            ib: (0, 0, 0),
            cb: [[Cb::default(); 16]; 3],
            srv: [[0; 128]; 3],
            uav: [[0; 8]; 3],
            smp: [[0; 16]; 3],
            rt: [Rt::default(); 8],
            ds: Ds::default(),
            blend: (0, [1.0; 4]),
            dss: (0, 0),
            rs: 0,
            viewports: smallvec::SmallVec::new(),
            scissors: smallvec::SmallVec::new(),
        }
    }
}

#[derive(Clone)]
struct PassInfo {
    rt_formats: smallvec::SmallVec<[Option<TextureFormat>; 8]>,
    pipeline_suffix: smallvec::SmallVec<[i64; 13]>,
    samples: u32,
    ds_format: Option<TextureFormat>,
    ro_depth: bool,
    ro_stencil: bool,
    width: u32,
    height: u32,
}
impl PassInfo {
    fn new(
        rt_formats: smallvec::SmallVec<[Option<TextureFormat>; 8]>,
        samples: u32,
        ds_format: Option<TextureFormat>,
        ro_depth: bool,
        ro_stencil: bool,
        width: u32,
        height: u32,
    ) -> Self {
        // Attachment formats and read-only flags are invariant throughout
        // the pass. Preserve the existing pipeline-key representation but
        // compute it once instead of formatting every attachment on each
        // draw that changes the pipeline state.
        let mut pipeline_suffix = smallvec::SmallVec::new();
        pipeline_suffix.extend(rt_formats.iter().map(|f| f.map(format_id).unwrap_or(-1)));
        pipeline_suffix.extend([
            -7,
            ds_format.map(format_id).unwrap_or(-1),
            samples as i64,
            ro_depth as i64,
            ro_stencil as i64,
        ]);
        Self {
            rt_formats,
            pipeline_suffix,
            samples,
            ds_format,
            ro_depth,
            ro_stencil,
            width,
            height,
        }
    }
}

#[cfg(test)]
#[test]
fn attachment_pipeline_key_preserves_formats_holes_and_read_only_flags() {
    let formats = smallvec::smallvec![
        Some(TextureFormat::Rgba8Unorm),
        None,
        Some(TextureFormat::Rgba16Float)
    ];
    let p = PassInfo::new(
        formats.clone(),
        4,
        Some(TextureFormat::Depth32Float),
        true,
        false,
        1920,
        1200,
    );
    assert_eq!(
        p.pipeline_suffix.as_slice(),
        &[
            format_id(TextureFormat::Rgba8Unorm),
            -1,
            format_id(TextureFormat::Rgba16Float),
            -7,
            format_id(TextureFormat::Depth32Float),
            4,
            1,
            0
        ]
    );
    let warm = PassInfo::new(
        formats.clone(),
        4,
        Some(TextureFormat::Depth32Float),
        true,
        false,
        1,
        1,
    );
    assert_eq!(p.pipeline_suffix, warm.pipeline_suffix);
    let writable = PassInfo::new(
        formats,
        4,
        Some(TextureFormat::Depth32Float),
        false,
        false,
        1,
        1,
    );
    assert_ne!(p.pipeline_suffix, writable.pipeline_suffix);
}
#[derive(Default)]
struct PassSt {
    pl: Option<u64>,
    bg: [Option<(u64, u32)>; 2],
    vb: [Option<(u64, u64)>; 16],
    ib: Option<(u64, IndexFormat, u64)>,
    vp: Option<[f32; 6]>,
    sc: Option<[u32; 4]>,
    bf: Option<[f64; 4]>,
    sref: Option<u32>,
}

struct Pl {
    pipeline: RenderPipeline,
    uid: u64,
    used: std::cell::Cell<bool>,
    recipe_id: Option<u64>,
    vb_req: Vec<VbReq>,
    label: String,
}

struct PipeJob {
    label: String,
    layout: PipelineLayout,
    vmod: ShaderModule,
    fmod: Option<ShaderModule>,
    vbs: Vec<Option<(u64, VertexStepMode, Vec<VertexAttribute>)>>,
    primitive: PrimitiveState,
    depth_stencil: Option<DepthStencilState>,
    multisample: MultisampleState,
    targets: Vec<Option<ColorTargetState>>,
}
enum PipeEntry {
    Pending,
    Done(Option<Rc<Pl>>),
}

struct PipeStates {
    sig: Vec<SigEl>,
    rs: Option<Rc<StateObj>>,
    blend: Option<Rc<StateObj>>,
    dss: Option<Rc<StateObj>>,
}

const RECIPE_LIMIT: u64 = 32 << 20;

// Match str::lines for LF, CRLF and a final line without a terminator.
fn recipe_record(line: &str) -> &str {
    match line.strip_suffix('\n') {
        Some(record) => record.strip_suffix('\r').unwrap_or(record),
        None => line,
    }
}

#[cfg(test)]
#[test]
fn compact_recipe_records_preserve_previous_hashes_and_json() {
    let catalog = "{\"vs\":\"a\"}\r\n{\"vs\":\"b\"}\n{\"vs\":\"c\"}";
    let expected: Vec<_> = catalog.lines().collect();
    let compact: Vec<Box<str>> = catalog
        .split_inclusive('\n')
        .map(|l| recipe_record(l).into())
        .collect();
    assert_eq!(expected.len(), compact.len());
    for (old, new) in expected.iter().zip(&compact) {
        assert_eq!(stable_hash(old), stable_hash(&new.as_ref()));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(old).unwrap(),
            serde_json::from_str::<serde_json::Value>(new).unwrap()
        );
    }
}
static PIPE_CACHE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("MUGUET_PIPE_CACHE").map_or(true, |v| v != "0"));
static SHADER_AWARE_WARMUP: LazyLock<bool> =
    LazyLock::new(|| std::env::var("WGR_SHADER_AWARE_WARMUP").as_deref() == Ok("1"));

fn missing_recipe_shader<'a>(
    recipe: &'a serde_json::Value,
    seen: &HashSet<String>,
) -> Option<&'a str> {
    ["vs", "ps"]
        .into_iter()
        .filter_map(|name| recipe[name].as_str())
        .find(|hash| !hash.is_empty() && !seen.contains(*hash))
}

#[cfg(test)]
#[test]
fn warm_recipe_waits_for_both_shader_declarations() {
    let recipe = serde_json::json!({"vs":"a","ps":"b"});
    let mut seen = HashSet::new();
    assert_eq!(missing_recipe_shader(&recipe, &seen), Some("a"));
    seen.insert("a".into());
    assert_eq!(missing_recipe_shader(&recipe, &seen), Some("b"));
    seen.insert("b".into());
    assert_eq!(missing_recipe_shader(&recipe, &seen), None);
    assert_eq!(
        missing_recipe_shader(&serde_json::json!({"vs":"a","ps":null}), &seen),
        None
    );
}

fn parse_format(name: &str) -> Option<TextureFormat> {
    use TextureFormat as F;
    const ALL: &[TextureFormat] = &[
        F::R8Unorm,
        F::R8Snorm,
        F::R8Uint,
        F::R8Sint,
        F::R16Uint,
        F::R16Sint,
        F::R16Unorm,
        F::R16Snorm,
        F::R16Float,
        F::Rg8Unorm,
        F::Rg8Snorm,
        F::Rg8Uint,
        F::Rg8Sint,
        F::R32Uint,
        F::R32Sint,
        F::R32Float,
        F::Rg16Uint,
        F::Rg16Sint,
        F::Rg16Unorm,
        F::Rg16Snorm,
        F::Rg16Float,
        F::Rgba8Unorm,
        F::Rgba8UnormSrgb,
        F::Rgba8Snorm,
        F::Rgba8Uint,
        F::Rgba8Sint,
        F::Bgra8Unorm,
        F::Bgra8UnormSrgb,
        F::Rgb9e5Ufloat,
        F::Rgb10a2Uint,
        F::Rgb10a2Unorm,
        F::Rg11b10Ufloat,
        F::Rg32Uint,
        F::Rg32Sint,
        F::Rg32Float,
        F::Rgba16Uint,
        F::Rgba16Sint,
        F::Rgba16Unorm,
        F::Rgba16Snorm,
        F::Rgba16Float,
        F::Rgba32Uint,
        F::Rgba32Sint,
        F::Rgba32Float,
        F::Stencil8,
        F::Depth16Unorm,
        F::Depth24Plus,
        F::Depth24PlusStencil8,
        F::Depth32Float,
        F::Depth32FloatStencil8,
    ];
    ALL.iter().copied().find(|f| format!("{f:?}") == name)
}

fn compile_pipeline(
    device: &Device,
    job: &PipeJob,
    cache: Option<&PipelineCache>,
) -> Option<RenderPipeline> {
    let started = Instant::now();
    let vbs: Vec<Option<VertexBufferLayout>> = job
        .vbs
        .iter()
        .map(|v| {
            v.as_ref().map(|(stride, step, attrs)| VertexBufferLayout {
                array_stride: *stride,
                step_mode: *step,
                attributes: attrs,
            })
        })
        .collect();
    let desc = RenderPipelineDescriptor {
        label: Some(&job.label),
        layout: Some(&job.layout),
        vertex: VertexState {
            module: &job.vmod,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            buffers: &vbs,
        },
        primitive: job.primitive,
        depth_stencil: job.depth_stencil.clone(),
        multisample: job.multisample,
        fragment: job.fmod.as_ref().map(|m| FragmentState {
            module: m,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            targets: &job.targets,
        }),
        multiview_mask: None,
        cache,
    };
    let scope = device.push_error_scope(ErrorFilter::Validation);
    let p = device.create_render_pipeline(&desc);
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    if elapsed >= 20.0 {
        crate::bridge::emit(
            serde_json::json!({"type":"native_pipeline_slow","duration_ms":elapsed,"timestamp_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0,|d|d.as_millis())}),
        );
    }
    match pollster::block_on(scope.pop()) {
        None => Some(p),
        Some(e) => {
            let msg = error_chain(&e);
            log_once(
                &format!("pipeline:{}", &msg[..msg.len().min(160)]),
                &format!(
                    "pipeline {} failed: {}",
                    job.label,
                    &msg[..msg.len().min(1500)]
                ),
            );
            None
        }
    }
}

#[derive(Clone, Copy)]
struct VbReq {
    slot: u32,
    instance: bool,
    stride: u64,
    last: u64,
}

#[derive(Clone, Copy, Default)]
struct PendingClear {
    color: Option<Color>,
    depth: Option<f32>,
    stencil: Option<u32>,
}

struct Chunk {
    buf: Buffer,
    id: u64,
    base: u64,
    stage: Vec<u8>,
    lo: u64,
    hi: u64,
}

static SHARED_CPU_STAGE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("WGR_SHARED_CPU_STAGE").as_deref() == Ok("1"));
static RING_STATS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("WGR_RING_STATS").as_deref() == Ok("1"));
// Only throttle polling while commands are actively arriving. Idle, frame
// boundaries and explicit GPU waits must continue to make forward progress.
static COMPLETION_POLL_INTERVAL: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_micros(
        std::env::var("WGR_COMPLETION_POLL_US")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v <= 1000)
            .unwrap_or(0),
    )
});

fn completion_poll_due(force: bool, elapsed: Duration, interval: Duration) -> bool {
    force || elapsed >= interval
}

#[test]
fn completion_poll_budget_never_delays_idle_or_frame_boundaries() {
    let interval = Duration::from_micros(250);
    assert!(!completion_poll_due(
        false,
        Duration::from_micros(249),
        interval
    ));
    assert!(completion_poll_due(false, interval, interval));
    assert!(completion_poll_due(true, Duration::ZERO, interval));
    assert!(completion_poll_due(false, Duration::ZERO, Duration::ZERO));
}

// Queue::write_buffer copies its input before returning. CPU staging is
// therefore reusable once all dirty ranges have been uploaded; the GPU
// buffer regions and their submission fences remain independent.
fn recycle_cpu_stage(chunks: &mut [Chunk], pool: &mut Vec<Vec<u8>>) {
    while pool.len() < chunks.len() {
        pool.push(Vec::new());
    }
    for (chunk, spare) in chunks.iter_mut().zip(pool.iter_mut()) {
        if chunk.lo < chunk.hi {
            continue;
        }
        if chunk.stage.capacity() > spare.capacity() {
            std::mem::swap(&mut chunk.stage, spare);
        }
        chunk.stage = Vec::new();
    }
}
struct BgResult {
    bg: BindGroup,
    uid: u64,
    dyn_off: Option<u32>,
}

struct PendingMap {
    buf: Buffer,
    done: Arc<AtomicBool>,
    kind: MapKind,
    started: std::time::Instant,
}
enum MapKind {
    Readback {
        flag: u64,
        rows: Vec<(u64, u64, u64)>,
    },
    Occlusion {
        list: Vec<(smallvec::SmallVec<[u64; 4]>, u64, u32)>,
    },
}

/// Pack only allocated, completed query slots into aligned resolve ranges.
/// No unissued queries are resolved; the returned offsets preserve the
/// original query-to-result association even across interrupted passes.
fn pack_query_slots(slots: &mut [u32]) -> (Vec<(std::ops::Range<u32>, u64)>, u64) {
    slots.sort_unstable();
    let mut ranges = Vec::new();
    let mut bytes = 0u64;
    let mut i = 0;
    while i < slots.len() {
        let first = slots[i];
        let mut end = first + 1;
        i += 1;
        while i < slots.len() && slots[i] <= end {
            end = end.max(slots[i] + 1);
            i += 1;
        }
        ranges.push((first..end, bytes));
        bytes += (u64::from(end - first) * 8).div_ceil(256) * 256;
    }
    (ranges, bytes)
}

#[cfg(test)]
mod query_packing_tests {
    use super::*;

    #[test]
    fn merges_adjacent_slots_without_resolving_holes() {
        let (ranges, bytes) = pack_query_slots(&mut [9, 2, 3, 8, 9, 5]);
        assert_eq!(ranges, vec![(2..4, 0), (5..6, 256), (8..10, 512)]);
        assert_eq!(bytes, 768);
        assert_eq!(pack_query_slots(&mut []).1, 0);
    }
    #[test]
    fn dense_queries_use_one_resolve_and_aligned_storage() {
        let mut slots: Vec<u32> = (0..1000).collect();
        let (ranges, bytes) = pack_query_slots(&mut slots);
        assert_eq!(ranges, vec![(0..1000, 0)]);
        assert_eq!(bytes, 8192);
    }
}

struct AstcJob {
    tex_id: u32,
    tex: Texture,
    mip: u32,
    origin: Origin3d,
    bx: u32,
    by: u32,
    layers: u32,
    dst_row: u32,
    src_word: u32,
    dst_byte: u64,
    first_block: u32,
}

#[derive(Default)]
struct QueryCompletions {
    results: Vec<(u64, u64, u32)>,
    batches: u64,
}

impl QueryCompletions {
    fn complete(&mut self, results: Vec<(u64, u64, u32)>) {
        self.results.extend(results);
        // Even a batch whose queries were deleted has a completion.
        self.batches += 1;
    }
}

#[cfg(test)]
#[test]
fn query_completion_counts_empty_batches() {
    let mut done = QueryCompletions::default();
    done.complete(vec![(8, 1, 2)]);
    done.complete(vec![]);
    let drained = std::mem::take(&mut done);
    assert_eq!(drained.batches, 2);
    assert_eq!(drained.results, vec![(8, 1, 2)]);
    assert_eq!(done.batches, 0);
}

pub struct Gpu {
    mem: SharedMemory,
    base: *mut u8,
    ring: u64,
    device: Device,
    queue: Queue,
    live_queries: std::collections::HashSet<u64>,
    query_done: Arc<Mutex<QueryCompletions>>,
    stale_query_writes: u64,
    bc_live: HashMap<u32, (TextureFormat, u64, u64)>,
    adapter: Adapter,
    surface: Option<(Surface<'static>, Arc<winit::window::Window>)>,
    surface_format: TextureFormat,
    surface_size: (u32, u32),
    objs: Vec<Option<Box<Obj>>>,
    /// A numeric guest ID can be destroyed and reused for a different GPU
    /// object. Cached bind groups must not alias the previous allocation.
    obj_gen: Vec<u64>,
    object_epoch: u64,
    sampler_epoch: [u64; 3],
    texture_epoch: u64,
    srv_epoch: [u64; 3],
    enc: Option<CommandEncoder>,
    // Batches end at render-pass boundaries; all command buffers are
    // submitted in original order in the same queue submission.
    sealed_encoders: Vec<CommandEncoder>,
    finishing_encoders: Vec<std::sync::mpsc::Receiver<CommandBuffer>>,
    encoder_pass_start: u64,
    encoder_draw_start: u64,
    finish_pool: Option<rayon::ThreadPool>,
    enc_epoch: u64,
    pass: Option<RenderPass<'static>>,
    pass_key: Option<smallvec::SmallVec<[u32; 40]>>,
    pass_targets_dirty: bool,
    pass_info: Option<PassInfo>,
    pass_st: PassSt,
    s: State,
    pdirty: bool,
    last_pl: Option<Rc<Pl>>,
    empty_vertex_layout: Rc<LayoutObj>,
    shader_index: crate::remote::ShaderIndex,
    shader_dir: PathBuf,
    map_programs: HashMap<String, Rc<Program>>,
    warm: std::collections::VecDeque<(u64, Box<str>)>,
    warm_seen: HashSet<String>,
    warm_waiting: HashMap<String, Vec<(u64, Box<str>)>>,
    warm_programs: HashMap<String, Rc<Program>>,
    shader_failures: HashMap<String, Instant>,
    warmed: u64,
    warm_t0: Option<Instant>,
    recipe_bytes: u64,
    recipe_batch: String,
    recipe_ids: HashSet<u64>,
    hot_recipe_ids: Vec<u64>,
    driver_pipeline_cache: Option<PipelineCache>,
    pipeline_layouts: FxHashMap<(u64, u64), PipelineLayout>,
    next_uid: u64,
    bgl_cache: FxHashMap<(u64, u128, u32, u32), (BindGroupLayout, u64)>,
    empty_bgl: Option<(BindGroupLayout, u64)>,
    pipelines: FxHashMap<Vec<i64>, PipeEntry>,
    pipe_jobs: Option<std::sync::mpsc::Sender<(u64, PipeJob)>>,
    pipe_results: std::sync::mpsc::Receiver<(u64, Option<RenderPipeline>)>,
    pipe_pending: HashMap<u64, (Vec<i64>, Vec<VbReq>, String, Option<u64>)>,
    pending_skips: u64,
    pending_skips0: u64,
    pipe_wait_left: Duration,
    lighting_waited: HashSet<Vec<i64>>,
    compute: HashMap<String, Option<(ComputePipeline, BindGroupLayout, u64, Rc<Program>)>>,
    bind_groups: FxHashMap<Vec<u64>, (BindGroup, u64, u64)>,
    uniform_belt: Option<wgpu::util::StagingBelt>,
    ubo_slots: Vec<Vec<Chunk>>,
    ubo_shared: Vec<(Buffer, u64)>,
    ubo_cpu_spares: Vec<Vec<u8>>,
    ubo_slot: usize,
    ubo_chunk: usize,
    ubo_off: u64,
    packed_uniform_cache: FxHashMap<UniformCacheKey, (usize, u64)>,
    uniform_layouts: FxHashMap<Vec<(u32, u64, u64)>, u64>,
    uniform_cache_on: bool,
    uniform_ab_epoch: Instant,
    dummy_tex: HashMap<String, TextureView>,
    ped_probes: HashSet<(u64, u64)>,
    dummy_smp: Option<Sampler>,
    dummy_cmp: Option<Sampler>,
    dummy_bufs: HashMap<u32, Buffer>,
    zero_vb: Option<Buffer>,
    zero_src: Option<Buffer>,
    scratch: Option<Buffer>,
    // Reusable owned snapshot of the guest upload payload. The ring is
    // shared with the game; never retain a borrowed pointer across submission.
    upload_snapshot: Vec<u8>,
    packed_bc_pipeline: Option<ComputePipeline>,
    proxy_pipelines: HashMap<&'static str, RenderPipeline>,
    unfilt: HashMap<u64, (u128, u128)>,
    nearest: HashMap<u32, Sampler>,
    ramp_tex: u32,
    ramp_view: Option<(u32, TextureView)>,
    white_view: Option<TextureView>,
    f2d_pipeline: Option<RenderPipeline>,
    bc1_astc: Option<ComputePipeline>,
    astc_jobs: Vec<AstcJob>,
    astc_src: Vec<u8>,
    astc_dst_bytes: u64,
    astc_blocks: u32,
    astc_pending: std::collections::HashSet<u32>,
    astc_in_encoder: u32,
    blit: Option<RenderPipeline>,
    mip_pipelines: HashMap<TextureFormat, RenderPipeline>,
    mip_sampler: Option<Sampler>,
    occlusion_set: Option<QuerySet>,
    occlusion_resolve_scratch: Option<Buffer>,
    occlusion_next: u32,
    occlusion_active: Option<u32>,
    occlusion_pass_slot: Option<u32>,
    pending_resolve: Vec<(u32, u32, Vec<u32>)>,
    pending_events: Vec<(u32, u32, u64)>,
    pending_maps: Vec<PendingMap>,
    last_completion_poll: Instant,
    readback_batch: Vec<(Buffer, MapKind)>,
    readback_pool: HashMap<u64, Vec<Buffer>>,
    readback_pool_bytes: u64,
    readback_pool_items: usize,
    counter_src: Option<Buffer>,
    counter_slot: u32,
    frame_slot_done: Vec<Option<SubmissionIndex>>,
    last_submit: Option<SubmissionIndex>,
    vb_avail: [u64; 16],
    dbg_idx: u64,

    draws: u64,
    skipped: u64,
    presents: u64,
    pipe_creates: u64,
    fps_t0: Instant,
    fps_n0: u64,
    fps_d0: u64,
    perf: PerfCounters,
    perf_frame_start: Instant,
    frame_phases: FramePhases,
    phase_frame_start: Instant,
    errors: Arc<AtomicU64>,

    inflight: Arc<AtomicU64>,
    instance: Instance,

    pending_clears: HashMap<u32, Vec<(u32, u32, PendingClear)>>,
    clears_folded: u64,
    submits: u64,
    submits0: u64,
    passes: u64,
    passes0: u64,
    frame_size: (u32, u32),
}

unsafe impl Send for Gpu {}

pub fn max_msaa() -> u32 {
    let mut d = InstanceDescriptor::new_without_display_handle();
    d.backends = native_backends();
    let Ok(adapter) =
        pollster::block_on(Instance::new(d).request_adapter(&RequestAdapterOptions::default()))
    else {
        return 4;
    };
    let formats = [
        TextureFormat::Rgba8Unorm,
        TextureFormat::Rgba16Float,
        TextureFormat::Rg11b10Ufloat,
        TextureFormat::Depth32FloatStencil8,
    ];
    [16, 8, 4, 2]
        .into_iter()
        .find(|&n| {
            formats.iter().all(|f| {
                adapter
                    .get_texture_format_features(*f)
                    .flags
                    .sample_count_supported(n)
            })
        })
        .unwrap_or(1)
}

impl Gpu {
    fn new(
        mem: SharedMemory,
        ring: u64,
        _size: u64,
        dbg: u64,
        handoff: Option<SurfaceHandoff>,
    ) -> anyhow::Result<Gpu> {
        // Start the bounded logger before entering the render loop.
        let _ = &*STATS_LOG;
        log(&format!("renderer profile: parallel={} workers={} batch_passes={} uniform_chunk_mib={} local_bind_cache={} shared_uniform_layouts={} local_bind_epochs={} shader_aware_warmup={}", *PARALLEL_FINISH,*ENCODER_WORKERS,*ENCODER_BATCH_PASSES,*UNIFORM_CHUNK_BYTES >> 20,*LOCAL_BG_CACHE,*SHARED_UNIFORM_LAYOUTS,*LOCAL_BG_EPOCHS,*SHADER_AWARE_WARMUP));
        let (base, _) = mem_base_len(&mem);
        let (instance, surface) = match handoff {
            Some(h) => (h.instance, Some((h.surface, h.window))),
            None => {
                let mut d = InstanceDescriptor::new_without_display_handle();
                d.backends = native_backends();
                (Instance::new(d), None)
            }
        };
        let adapter = pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
            power_preference: PowerPreference::HighPerformance,
            compatible_surface: surface.as_ref().map(|s| &s.0),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))?;
        let want = Features::TEXTURE_COMPRESSION_BC
            | Features::TEXTURE_COMPRESSION_BC_SLICED_3D
            | Features::DEPTH32FLOAT_STENCIL8
            | Features::FLOAT32_FILTERABLE
            | Features::INDIRECT_FIRST_INSTANCE
            | Features::RG11B10UFLOAT_RENDERABLE
            | Features::BGRA8UNORM_STORAGE
            | Features::DEPTH_CLIP_CONTROL
            | Features::CLIP_DISTANCES
            | Features::DUAL_SOURCE_BLENDING
            | Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES
            | Features::TEXTURE_COMPRESSION_ASTC;
        let want = if std::env::var("WGR_DRIVER_PIPELINE_CACHE").as_deref() == Ok("0") {
            want
        } else {
            want | Features::PIPELINE_CACHE
        };
        let features = want & adapter.features();
        if !features.contains(Features::FLOAT32_FILTERABLE) {
            F32_HALF.store(true, Ordering::Relaxed);
            log("this GPU can't filter 32-bit float textures: sampling them as 16-bit");
        }
        if !features.contains(Features::TEXTURE_COMPRESSION_BC)
            || std::env::var_os("MUGUET_SOFT_BC").is_some()
        {
            BC_SOFT.store(true, Ordering::Relaxed);
            log("this GPU can't read BC textures: decoding them on the CPU");
            if features.contains(Features::TEXTURE_COMPRESSION_ASTC)
                && std::env::var_os("MUGUET_NO_ASTC").is_none()
            {
                BC1_ASTC.store(true, Ordering::Relaxed);
                log("BC1 textures are transcoded to ASTC 4x4 on the GPU");
            }
        }
        let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
            label: Some("muguet"),
            required_features: features,
            required_limits: adapter.limits(),
            ..Default::default()
        }))?;
        let errors = Arc::new(AtomicU64::new(0));
        {
            let errors = errors.clone();
            let mem2 = mem.clone();
            let kinds: Mutex<HashMap<String, u64>> = Mutex::new(HashMap::new());
            device.on_uncaptured_error(Arc::new(move |e: Error| {
                errors.fetch_add(1, Ordering::Relaxed);
                atomic(&mem2, ring + 16).fetch_add(1, Ordering::Relaxed);
                let msg = error_chain(&e);
                let key: String = msg
                    .chars()
                    .filter(|c| !c.is_ascii_digit())
                    .take(200)
                    .collect();
                let mut k = kinds.lock().unwrap();
                let n = k.entry(key).or_insert(0);
                *n += 1;
                if *n == 1 && k.len() <= 60 {
                    log(&format!("validation error: {}", &msg[..msg.len().min(900)]));
                }
            }));
            device.set_device_lost_callback(|reason, message| {
                log(&format!("GPU device lost ({reason:?}): {message}"))
            });
        }
        let info = adapter.get_info();
        log(&format!(
            "diagnostic flags: lighting_trace={} skip_trace={} ped_probe={} stencil_bypass={}",
            std::env::var("MUGUET_DIAG_LIGHTING_TRACE").as_deref() == Ok("1"),
            std::env::var("MUGUET_DIAG_SKIPPED_DRAWS").as_deref() == Ok("1"),
            std::env::var("MUGUET_PED_DEBUG_ALBEDO").as_deref() == Ok("1"),
            std::env::var("MUGUET_DIAG_LIGHTING_STENCIL").as_deref() == Ok("off"),
        ));
        if std::env::var("MUGUET_PED_DEBUG_ALBEDO").as_deref() == Ok("1") {
            log("DIAGNOSTIC PED PROBE ACTIVE: native GPU process received MUGUET_PED_DEBUG_ALBEDO=1");
        }
        log(&format!(
            "device ready: {} ({:?}), features {:?}",
            info.name, info.backend, features
        ));
        let surface_format = surface
            .as_ref()
            .map(|(s, _)| {
                let caps = s.get_capabilities(&adapter);
                caps.formats
                    .iter()
                    .copied()
                    .find(|f| !f.is_srgb())
                    .unwrap_or(caps.formats[0])
            })
            .unwrap_or(TextureFormat::Bgra8Unorm);
        let shader_dir = PathBuf::from(std::env::var("MUGUET_SHADERS").unwrap_or_default());
        let shader_index = crate::remote::shader_index().unwrap_or_else(|| {
            let index_text =
                std::fs::read_to_string(shader_dir.join("index.json")).unwrap_or_else(|e| {
                    log(&format!("no shader index at {}: {e}", shader_dir.display()));
                    "{}".into()
                });
            Arc::new(serde_json::from_str(&index_text).unwrap_or_default())
        });
        log(&format!(
            "shader index: {} entries from {}",
            shader_index.len(),
            shader_dir.display()
        ));

        // Empty cache: no external driver binaries are deserialized. The
        // adapter can reuse compiled shader/pipeline data within this run.
        let driver_pipeline_cache = features.contains(Features::PIPELINE_CACHE).then(|| unsafe {
            device.create_pipeline_cache(&PipelineCacheDescriptor {
                label: Some("WGR session pipeline cache"),
                data: None,
                fallback: true,
            })
        });
        log(&format!(
            "session driver pipeline cache: {}",
            driver_pipeline_cache.is_some()
        ));
        let (res_tx, pipe_results) = std::sync::mpsc::channel::<(u64, Option<RenderPipeline>)>();
        let pipe_jobs = {
            let (job_tx, job_rx) = std::sync::mpsc::channel::<(u64, PipeJob)>();
            let job_rx = Arc::new(Mutex::new(job_rx));
            for i in 0..4 {
                let (dev, rx, tx) = (device.clone(), job_rx.clone(), res_tx.clone());
                let cache = driver_pipeline_cache.clone();
                std::thread::Builder::new()
                    .name(format!("pipeline-compile-{i}"))
                    .spawn(move || loop {
                        let job = rx.lock().unwrap().recv();
                        let Ok((id, job)) = job else { return };
                        let p = compile_pipeline(&dev, &job, cache.as_ref());
                        if tx.send((id, p)).is_err() {
                            return;
                        }
                    })
                    .expect("spawn compile thread");
            }
            Some(job_tx)
        };
        Ok(Gpu {
            live_queries: Default::default(),
            query_done: Default::default(),
            stale_query_writes: 0,
            bc_live: HashMap::new(),
            instance: instance.clone(),
            pending_clears: HashMap::new(),
            clears_folded: 0,
            pipe_jobs,
            pipe_results,
            pipe_pending: HashMap::new(),
            pending_skips: 0,
            pending_skips0: 0,
            perf: PerfCounters::default(),
            perf_frame_start: Instant::now(),
            frame_phases: FramePhases::default(),
            phase_frame_start: Instant::now(),
            pipe_wait_left: PIPELINE_WAIT,
            lighting_waited: HashSet::new(),
            base,
            mem,
            ring,
            uniform_belt: (std::env::var("WGR_UNIFORM_BELT").as_deref() == Ok("1"))
                .then(|| wgpu::util::StagingBelt::new(device.clone(), *UNIFORM_CHUNK_BYTES)),
            device,
            queue,
            adapter,
            surface,
            surface_format,
            surface_size: (0, 0),
            objs: Vec::new(),
            obj_gen: Vec::new(),
            object_epoch: 0,
            sampler_epoch: [0; 3],
            texture_epoch: 0,
            srv_epoch: [0; 3],
            enc: None,
            sealed_encoders: Vec::new(),
            finishing_encoders: Vec::new(),
            encoder_pass_start: 0,
            encoder_draw_start: 0,
            finish_pool: if *PARALLEL_FINISH {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(*ENCODER_WORKERS)
                    .thread_name(|i| format!("gpu-encode-{i}"))
                    .build()
                    .ok()
            } else {
                None
            },
            enc_epoch: 1,
            pass: None,
            pass_key: None,
            pass_targets_dirty: true,
            pass_info: None,
            pass_st: PassSt::default(),
            map_programs: HashMap::new(),
            warm: Default::default(),
            warm_seen: HashSet::new(),
            warm_waiting: HashMap::new(),
            warm_programs: HashMap::new(),
            shader_failures: HashMap::new(),
            warmed: 0,
            warm_t0: None,
            recipe_bytes: 0,
            recipe_batch: String::new(),
            recipe_ids: HashSet::new(),
            hot_recipe_ids: Vec::new(),
            driver_pipeline_cache,
            pipeline_layouts: FxHashMap::default(),
            s: State::new(),
            pdirty: true,
            last_pl: None,
            empty_vertex_layout: Rc::new(LayoutObj {
                els: Vec::new(),
                slots: Vec::new(),
                stable: layout_stable(&[], &[]),
            }),
            shader_index,
            shader_dir,
            next_uid: 1,
            bgl_cache: FxHashMap::default(),
            empty_bgl: None,
            pipelines: FxHashMap::default(),
            compute: HashMap::new(),
            bind_groups: FxHashMap::default(),
            ubo_slots: (0..*UNIFORM_FRAME_SLOTS).map(|_| Vec::new()).collect(),
            ubo_shared: Vec::new(),
            ubo_cpu_spares: Vec::new(),
            ubo_slot: 0,
            ubo_chunk: 0,
            ubo_off: 0,
            packed_uniform_cache: FxHashMap::default(),
            uniform_layouts: FxHashMap::default(),
            uniform_cache_on: *UNIFORM_CACHE_ENABLED,
            uniform_ab_epoch: Instant::now(),
            dummy_tex: HashMap::new(),
            ped_probes: HashSet::new(),
            dummy_smp: None,
            dummy_cmp: None,
            dummy_bufs: HashMap::new(),
            zero_vb: None,
            zero_src: None,
            scratch: None,
            upload_snapshot: Vec::new(),
            packed_bc_pipeline: None,
            proxy_pipelines: HashMap::new(),
            unfilt: HashMap::new(),
            nearest: HashMap::new(),
            ramp_tex: 0,
            ramp_view: None,
            white_view: None,
            f2d_pipeline: None,
            bc1_astc: None,
            astc_jobs: Vec::new(),
            astc_src: Vec::new(),
            astc_dst_bytes: 0,
            astc_blocks: 0,
            astc_pending: Default::default(),
            astc_in_encoder: 0,
            blit: None,
            mip_pipelines: HashMap::new(),
            mip_sampler: None,
            occlusion_set: None,
            occlusion_resolve_scratch: None,
            occlusion_next: 0,
            occlusion_active: None,
            occlusion_pass_slot: None,
            pending_resolve: Vec::new(),
            pending_events: Vec::new(),
            pending_maps: Vec::new(),
            last_completion_poll: Instant::now(),
            readback_batch: Vec::new(),
            readback_pool: HashMap::new(),
            readback_pool_bytes: 0,
            readback_pool_items: 0,
            counter_src: None,
            counter_slot: 0,
            frame_slot_done: (0..*UNIFORM_FRAME_SLOTS).map(|_| None).collect(),
            last_submit: None,
            vb_avail: [0; 16],
            dbg_idx: if dbg != 0 { dbg + 424 } else { 0 },
            draws: 0,
            skipped: 0,
            presents: 0,
            pipe_creates: 0,
            fps_t0: Instant::now(),
            fps_n0: 0,
            fps_d0: 0,
            errors,
            inflight: Arc::new(AtomicU64::new(0)),
            submits: 0,
            submits0: 0,
            passes: 0,
            passes0: 0,
            frame_size: (0, 0),
        })
    }

    #[inline]
    fn u(&self, w: u64) -> u32 {
        unsafe { std::ptr::read_volatile(self.base.add((w * 4) as usize) as *const u32) }
    }
    #[inline]
    fn f(&self, w: u64) -> f32 {
        f32::from_bits(self.u(w))
    }
    fn bytes(&self, addr: u64, n: u64) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.base.add(addr as usize), n as usize) }
    }
    fn hdr(&self, w: u64) -> &AtomicI32 {
        atomic(&self.mem, self.ring + 4 * w)
    }
    fn uid(&mut self) -> u64 {
        self.next_uid += 1;
        self.next_uid
    }

    fn obj(&self, id: u32) -> Option<&Obj> {
        self.objs.get(id as usize).and_then(|o| o.as_deref())
    }
    fn obj_mut(&mut self, id: u32) -> Option<&mut Obj> {
        self.objs
            .get_mut(id as usize)
            .and_then(|o| o.as_deref_mut())
    }
    fn set_obj(&mut self, id: u32, o: Obj) {
        let i = id as usize;
        if i > 64 << 20 {
            log_once("hugeid", &format!("object id {id} out of range: ignored"));
            return;
        }
        if self.objs.len() <= i {
            self.objs.resize_with(i + 1, || None);
        }
        // A derived nearest sampler belongs to the old object generation,
        // not to the reusable guest ID. Invalidate on replacement as well.
        if matches!(self.obj(id), Some(Obj::State(_))) {
            self.nearest.remove(&id);
        }
        mark_resource_created(&mut self.obj_gen, i);
        self.object_epoch = self.object_epoch.wrapping_add(1);
        // Also handle replacement of an existing texture/view by another
        // object type, even if a guest reuses an ID without a destroy op.
        if matches!(&o, Obj::Tex(_) | Obj::Srv(_) | Obj::Uav(_))
            || matches!(self.obj(id), Some(Obj::Tex(_) | Obj::Srv(_) | Obj::Uav(_)))
        {
            self.texture_epoch = self.texture_epoch.wrapping_add(1);
        }
        self.objs[i] = Some(Box::new(o));
    }
    fn obj_generation(&self, id: u32) -> u64 {
        self.obj_gen.get(id as usize).copied().unwrap_or(0)
    }
    fn tex(&self, id: u32) -> Option<&Tex> {
        match self.obj(id) {
            Some(Obj::Tex(t)) => Some(t),
            _ => None,
        }
    }
    fn tex_mut(&mut self, id: u32) -> Option<&mut Tex> {
        match self.obj_mut(id) {
            Some(Obj::Tex(t)) => Some(t),
            _ => None,
        }
    }
    fn buf(&self, id: u32) -> Option<&Buf> {
        match self.obj(id) {
            Some(Obj::Buf(b)) => Some(b),
            _ => None,
        }
    }
    fn buf_mut(&mut self, id: u32) -> Option<&mut Buf> {
        match self.obj_mut(id) {
            Some(Obj::Buf(b)) => Some(b),
            _ => None,
        }
    }
    fn view_obj(&self, id: u32) -> Option<&ViewObj> {
        match self.obj(id) {
            Some(Obj::Srv(v)) | Some(Obj::Uav(v)) => Some(v),
            _ => None,
        }
    }
    fn view_obj_mut(&mut self, id: u32) -> Option<&mut ViewObj> {
        match self.obj_mut(id) {
            Some(Obj::Srv(v)) | Some(Obj::Uav(v)) => Some(v),
            _ => None,
        }
    }
    fn state(&self, id: u32) -> Option<Rc<StateObj>> {
        match self.obj(id) {
            Some(Obj::State(s)) => Some(s.clone()),
            _ => None,
        }
    }
    fn use_tex(&mut self, id: u32) {
        let e = self.enc_epoch;
        if let Some(t) = self.tex_mut(id) {
            t.enc = e;
        }
    }
    fn use_buf(&mut self, id: u32) {
        let e = self.enc_epoch;
        if let Some(b) = self.buf_mut(id) {
            b.enc = e;
        }
    }
    fn used(&self, id: u32) -> bool {
        match self.obj(id) {
            Some(Obj::Tex(t)) => t.enc == self.enc_epoch,
            Some(Obj::Buf(b)) => b.enc == self.enc_epoch,
            _ => false,
        }
    }

    fn scoped<T>(&self, what: &str, f: impl FnOnce(&Device) -> T) -> Option<T> {
        self.scoped_lazy(|| what.to_owned(), f)
    }

    fn scoped_lazy<T>(
        &self,
        what: impl FnOnce() -> String,
        f: impl FnOnce(&Device) -> T,
    ) -> Option<T> {
        let scope = self.device.push_error_scope(ErrorFilter::Validation);
        let v = f(&self.device);
        match pollster::block_on(scope.pop()) {
            None => Some(v),
            Some(e) => {
                let what = what();
                let msg = format!("{e:?}");
                log_once(
                    &format!("{what}:{}", &msg[..msg.len().min(160)]),
                    &format!("{what} failed: {}", &msg[..msg.len().min(1500)]),
                );
                None
            }
        }
    }

    fn encoder(&mut self) -> &mut CommandEncoder {
        if self.enc.is_none() {
            self.encoder_pass_start = self.passes;
            self.encoder_draw_start = self.draws;
            self.enc = Some(
                self.device
                    .create_command_encoder(&CommandEncoderDescriptor::default()),
            );
        }
        self.enc.as_mut().unwrap()
    }
    fn end_pass(&mut self) {
        if let Some(mut p) = self.pass.take() {
            if self.occlusion_pass_slot.take().is_some() {
                p.end_occlusion_query();
            }
            drop(p);
            self.pass_key = None;
            self.pass_info = None;
            self.pass_st = PassSt::default();
            if self.finish_pool.is_some()
                && self.sealed_encoders.len() + self.finishing_encoders.len()
                    < *ENCODER_MAX_BATCHES - 1
                && encoder_batch_full(
                    self.passes.saturating_sub(self.encoder_pass_start),
                    self.draws.saturating_sub(self.encoder_draw_start),
                    *ENCODER_BATCH_PASSES,
                    *ENCODER_BATCH_DRAWS,
                )
            {
                if let Some(enc) = self.enc.take() {
                    if *EARLY_ENCODER_FINISH {
                        let (tx, rx) = std::sync::mpsc::sync_channel(1);
                        self.finish_pool.as_ref().unwrap().spawn(move || {
                            let _ = tx.send(enc.finish());
                        });
                        self.finishing_encoders.push(rx);
                    } else {
                        self.sealed_encoders.push(enc);
                    }
                }
            }
        }
    }
    fn flush(&mut self) {
        self.flush_astc();
        self.astc_in_encoder = 0;
        self.end_pass();
        let phase_start = (*FRAME_PHASES).then(Instant::now);
        let uniform_start = (*PERF_DIAGNOSTICS).then(Instant::now);
        let uploads = self.flush_uniforms();
        if *FRAME_PHASES {
            self.frame_phases.upload_us += phase_us(phase_start);
            self.frame_phases.flushes += 1;
        }
        if let Some(start) = uniform_start {
            self.perf.uniform_upload_ms += start.elapsed().as_secs_f64() * 1000.0;
        }
        let resolves = if self.pending_resolve.is_empty() {
            None
        } else {
            self.record_resolves()
        };
        if uploads.is_some()
            || self.enc.is_some()
            || !self.sealed_encoders.is_empty()
            || !self.finishing_encoders.is_empty()
        {
            let finish_start = (*PERF_DIAGNOSTICS).then(Instant::now);
            let phase_start = (*FRAME_PHASES).then(Instant::now);
            let commands: smallvec::SmallVec<[CommandBuffer; 8]> =
                if !self.finishing_encoders.is_empty() {
                    // Finish the tail while workers validate earlier batches.
                    // Receive in recording order, never completion order.
                    let tail = self.enc.take().map(CommandEncoder::finish);
                    self.finishing_encoders
                        .drain(..)
                        .map(|rx| rx.recv().expect("encoder finish worker disconnected"))
                        .chain(tail)
                        .collect()
                } else if self.sealed_encoders.is_empty() {
                    self.enc
                        .take()
                        .map(CommandEncoder::finish)
                        .into_iter()
                        .collect()
                } else {
                    let mut encoders = std::mem::take(&mut self.sealed_encoders);
                    encoders.extend(self.enc.take());
                    use rayon::prelude::*;
                    // Indexed collection retains original encoder order. Each
                    // encoder's deferred validation and resource tracking stays
                    // enabled; queue.submit inserts inter-buffer transitions.
                    let pool = self
                        .finish_pool
                        .as_ref()
                        .expect("sealed encoder without finish pool");
                    pool.install(move || {
                        encoders
                            .into_par_iter()
                            .map(CommandEncoder::finish)
                            .collect::<Vec<_>>()
                    })
                    .into()
                };
            if let Some(start) = finish_start {
                self.perf.finish_ms += start.elapsed().as_secs_f64() * 1000.0;
            }
            if *FRAME_PHASES {
                self.frame_phases.finish_us += phase_us(phase_start);
            }
            let submit_start = (*PERF_DIAGNOSTICS).then(Instant::now);
            let phase_start = (*FRAME_PHASES).then(Instant::now);
            // Make all uploads visible before the first draw, including early-finished encoders.
            let idx = self.queue.submit(uploads.into_iter().chain(commands));
            if *FRAME_PHASES {
                self.frame_phases.submit_us += phase_us(phase_start);
            }
            if let Some(start) = submit_start {
                self.perf.submit_ms += start.elapsed().as_secs_f64() * 1000.0;
            }
            self.last_submit = Some(idx);
            self.submits += 1;
            self.on_submitted();
            self.counter_slot = 0;
        } else if !self.pending_events.is_empty() {
            // Queries with no recorded GPU commands still need completion.
            // A queue callback preserves ordering with prior submissions and
            // prevents hanging on an event when there is no encoder to submit.
            self.on_submitted();
        }
        if let Some(r) = resolves {
            self.map_pending(r.buf, r.kind);
        }
        // All copies in the current encoder are now submitted. Mapping any
        // of these buffers before submission would violate wgpu ordering.
        for (buffer, kind) in std::mem::take(&mut self.readback_batch) {
            self.map_pending(buffer, kind);
        }
        self.enc_epoch += 1;
    }

    fn run(&mut self) -> ! {
        self.load_recipes();
        let mut tail = RING_DATA as i32;
        self.hdr(1).store(tail, Ordering::SeqCst);
        self.hdr(2).store(1, Ordering::SeqCst);
        log("running");
        loop {
            if SUSPENDED.load(Ordering::Relaxed) {
                let _ = self.device.poll(PollType::Wait {
                    submission_index: None,
                    timeout: None,
                });
                while SUSPENDED.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let head = self.hdr(0).load(Ordering::SeqCst);
            self.service_completions(head == tail);
            if head == tail {
                if !self.pending_events.is_empty() || !self.pending_resolve.is_empty() {
                    if *PERF_DIAGNOSTICS {
                        self.perf.flush_idle_query += 1;
                    }
                    self.flush();
                }
                self.hdr(5).store(1, Ordering::SeqCst);
                if self.hdr(0).load(Ordering::SeqCst) != tail {
                    self.hdr(5).store(0, Ordering::SeqCst);
                    continue;
                }
                if !self.warm.is_empty() {
                    self.warm_step(Duration::from_millis(3));
                    while let Ok((done, pipeline)) = self.pipe_results.try_recv() {
                        self.finish_pipeline(done, pipeline);
                    }
                }
                let timeout = if self.pending_maps.is_empty()
                    && self.inflight.load(Ordering::SeqCst) == 0
                    && self.warm.is_empty()
                {
                    100
                } else {
                    1
                };
                let idle_start = Instant::now();
                let _ = self.mem.atomic_wait32(
                    self.ring,
                    tail as u32,
                    Some(Duration::from_millis(timeout)),
                );
                if *PERF_DIAGNOSTICS {
                    self.perf.idle_wait_ns += idle_start.elapsed().as_nanos() as u64;
                }
                if *FRAME_PHASES {
                    self.frame_phases.idle_us += idle_start.elapsed().as_micros() as u64;
                }
                self.hdr(5).store(0, Ordering::SeqCst);
                continue;
            }
            tail = self.run_commands(tail, head);
            self.hdr(1).store(tail, Ordering::SeqCst);
            let _ = self.mem.atomic_notify(self.ring + 4, u32::MAX);
        }
    }

    fn run_commands(&mut self, mut tail: i32, head: i32) -> i32 {
        let ring_w = self.ring / 4;
        let mut since = 0u32;
        let mut executed = 0i32;
        while tail != head {
            let base = ring_w + (tail as u64 >> 2);
            let op = self.u(base);
            let n = self.u(base + 1) as u64;
            if op == 1 {
                tail = RING_DATA as i32;
                continue;
            }
            let p = base + 2;
            // Only combine adjacent readback commands that are already in
            // the published guest ring. Flush before any other opcode, or
            // before returning to an idle ring so a waiting guest is woken.
            if op != 42 {
                self.flush_readbacks();
            }
            let op_start = (*PERF_DIAGNOSTICS).then(Instant::now);
            self.exec(op, p, n);
            if let Some(start) = op_start {
                if let Some(slot) = self.perf.opcode_ns.get_mut(op as usize) {
                    *slot += start.elapsed().as_nanos() as u64;
                    self.perf.opcode_calls[op as usize] += 1;
                }
            }
            executed += 1;
            tail += (n * 4 + 8) as i32;
            since += 1;
            if since >= 512 {
                self.flush_readbacks();
                since = 0;
                self.hdr(3).fetch_add(executed, Ordering::Relaxed);
                executed = 0;
                self.hdr(1).store(tail, Ordering::SeqCst);
                let _ = self.mem.atomic_notify(self.ring + 4, u32::MAX);
                self.service_completions(false);
            }
        }
        self.flush_readbacks();
        self.hdr(3).fetch_add(executed, Ordering::Relaxed);
        tail
    }

    fn exec(&mut self, op: u32, p: u64, n: u64) {
        let mb = self.base;
        let u = move |w: u64| unsafe {
            std::ptr::read_volatile(mb.add(((p + w) * 4) as usize) as *const u32)
        };
        match op {
            0 | 2 => {}
            3 => self.create_texture(u(0), u(1), u(2), u(3), u(4), u(5), u(6), u(7), u(8), u(9)),
            4 => self.destroy(u(0)),
            5 => self.clear_rt(
                u(0),
                u(1),
                u(2),
                [self.f(p + 3), self.f(p + 4), self.f(p + 5), self.f(p + 6)],
            ),
            6 => self.clear_ds(u(0), u(1), u(2), u(3), self.f(p + 4), u(5)),
            7 => self.present(u(0)),
            8 => {
                if *PERF_DIAGNOSTICS {
                    self.perf.flush_sync += 1;
                }
                self.flush();
                let _ = self.device.poll(PollType::Wait {
                    submission_index: None,
                    timeout: None,
                });
                let addr = u(0) as u64 + u(1) as u64 * 4294967296;
                atomic(&self.mem, addr).store(u(2) as i32, Ordering::SeqCst);
                let _ = self.mem.atomic_notify(addr, u32::MAX);
            }
            9 => {}
            10 => {
                let len = u(0) as u64;
                let text = String::from_utf8_lossy(self.bytes((p + 1) * 4, len)).into_owned();
                if text == "stats" {
                    self.log_stats();
                } else {
                    log(&text);
                }
            }
            11 => self.create_buffer(u(0), u(1), u(2), u(3), u(4)),
            12 | 47 => self.upload_buffer(u(0), u(1) as u64, u(2) as u64, (p + 3) * 4, op == 47),
            13 => self.upload_texture(
                u(0),
                u(1),
                u(2),
                u(3),
                u(4),
                u(5),
                u(6),
                u(7),
                u(8),
                u(9),
                u(10),
                u(11) as u64,
                (p + 12) * 4,
            ),
            14 => self.create_shader(p),
            15 => self.create_layout(p),
            16 => self.create_state(p, n),
            17 => self.create_view(p, false),
            37 => self.create_view(p, true),
            18 => {
                let st = u(0) as usize;
                if st < 3 && self.s.shader[st] != u(1) {
                    self.s.shader[st] = u(1);
                    self.pdirty = true;
                }
            }
            19 => {
                if self.s.layout != u(0) {
                    self.s.layout = u(0);
                    self.pdirty = true;
                }
            }
            20 => {
                if self.s.topo != u(0) {
                    self.s.topo = u(0);
                    self.pdirty = true;
                }
            }
            21 => {
                let (s, c) = (u(0) as usize, u(1) as usize);
                for i in 0..c {
                    if s + i >= 16 {
                        break;
                    }
                    let (nb, ns, no) = (
                        u(2 + i as u64 * 3),
                        u(3 + i as u64 * 3),
                        u(4 + i as u64 * 3),
                    );
                    let v = &mut self.s.vb[s + i];
                    if v.stride != ns || (v.buf == 0) != (nb == 0) {
                        self.pdirty = true;
                    }
                    *v = Vb {
                        buf: nb,
                        stride: ns,
                        offset: no,
                    };
                }
            }
            22 => {
                if self.s.ib.1 != u(1) || (self.s.ib.0 == 0) != (u(0) == 0) {
                    self.pdirty = true;
                }
                self.s.ib = (u(0), u(1), u(2));
            }
            23 => {
                let (st, s, c) = (u(0) as usize, u(1) as usize, u(2) as usize);
                for i in 0..c {
                    if s + i >= 16 || st >= 3 {
                        break;
                    }
                    self.s.cb[st][s + i] = Cb {
                        buf: u(3 + i as u64 * 3),
                        first: u(4 + i as u64 * 3),
                    };
                }
            }
            24 => {
                let (st, s, c) = (u(0) as usize, u(1) as usize, u(2) as usize);
                for i in 0..c {
                    if s + i < 128 && st < 3 {
                        let id = u(3 + i as u64);
                        if self.s.srv[st][s + i] != id {
                            self.s.srv[st][s + i] = id;
                            self.srv_epoch[st] = self.srv_epoch[st].wrapping_add(1);
                        }
                    }
                }
            }
            25 => {
                let (st, s, c) = (u(0) as usize, u(1) as usize, u(2) as usize);
                for i in 0..c {
                    if s + i < 16 && st < 3 {
                        let id = u(3 + i as u64);
                        if self.s.smp[st][s + i] != id {
                            self.s.smp[st][s + i] = id;
                            self.sampler_epoch[st] = self.sampler_epoch[st].wrapping_add(1);
                        }
                    }
                }
            }
            26 => {
                for i in 0..8 {
                    let q = i as u64 * 4;
                    let next = Rt {
                        tex: u(q),
                        mip: u(q + 1),
                        slice: u(q + 2),
                        fmt: u(q + 3),
                    };
                    if self.s.rt[i] != next {
                        self.pdirty = true;
                        self.pass_targets_dirty = true;
                        self.s.rt[i] = next;
                    }
                }
                let next = Ds {
                    tex: u(32),
                    mip: u(33),
                    slice: u(34),
                    fmt: u(35),
                    flags: u(36),
                };
                if self.s.ds != next {
                    self.pdirty = true;
                    self.pass_targets_dirty = true;
                    self.s.ds = next;
                }
            }
            27 => {
                if self.s.blend.0 != u(0) {
                    self.pdirty = true;
                }
                self.s.blend = (
                    u(0),
                    [
                        self.f(p + 1) as f64,
                        self.f(p + 2) as f64,
                        self.f(p + 3) as f64,
                        self.f(p + 4) as f64,
                    ],
                );
            }
            28 => {
                if self.s.dss.0 != u(0) {
                    self.pdirty = true;
                }
                self.s.dss = (u(0), u(1));
            }
            29 => {
                if self.s.rs != u(0) {
                    self.s.rs = u(0);
                    self.pdirty = true;
                }
            }
            30 => {
                let c = u(0) as usize;
                self.s.viewports = (0..c)
                    .map(|i| std::array::from_fn(|k| self.f(p + 1 + i as u64 * 6 + k as u64)))
                    .collect();
            }
            31 => {
                let c = u(0) as usize;
                self.s.scissors = (0..c)
                    .map(|i| std::array::from_fn(|k| self.u(p + 1 + i as u64 * 4 + k as u64)))
                    .collect();
            }
            32 => self.do_draw(p),
            33 => self.reset_state(),
            34 => self.copy_region(
                u(0),
                u(1),
                u(2),
                u(3),
                u(4),
                u(5),
                u(6),
                u(7) != 0,
                u(8),
                u(9),
                u(10),
                u(11),
                u(12),
                u(13),
            ),
            35 => self.copy_resource(u(0), u(1)),
            36 => self.resolve(u(0), u(1), u(2), u(3)),
            38 => {
                let (st, s0, c) = (u(0) as usize, u(1) as usize, u(2) as usize);
                for i in 0..c {
                    if s0 + i >= 8 || st >= 3 {
                        break;
                    }
                    let id = u(3 + i as u64);
                    self.s.uav[st][s0 + i] = id;
                    let init = u(3 + c as u64 + i as u64);
                    if init != 0xffff_ffff {
                        self.set_uav_counter(id, init);
                    }
                }
            }
            39 => self.do_dispatch(u(0), u(1), u(2)),
            40 => self.clear_uav(u(0), [u(2), u(3), u(4), u(5)]),
            41 => self.generate_mips(u(0)),
            42 => self.readback(p),
            43 => self.copy_counter(u(0), u(1) as u64, u(2)),
            44 => self.create_query(u(0), u(1), u(2) as u64 + u(3) as u64 * 4294967296),
            45 => self.begin_query(u(0)),
            46 => self.end_query(u(0), u(1)),
            other => log_once(&format!("op{other}"), &format!("unknown opcode {other}")),
        }
    }

    fn reset_state(&mut self) {
        self.pdirty = true;
        self.srv_epoch = self.srv_epoch.map(|e| e.wrapping_add(1));
        self.sampler_epoch = self.sampler_epoch.map(|e| e.wrapping_add(1));
        self.s = State::new();
        self.end_pass();
    }

    fn destroy(&mut self, id: u32) {
        if id == self.ramp_tex {
            self.ramp_tex = 0;
            self.ramp_view = None;
        }
        if self.astc_pending.contains(&id) {
            self.flush_astc();
        }
        self.pending_clears.remove(&id);
        if self.is_bound(id) {
            self.pdirty = true;
        }
        if self.obj(id).is_none() {
            return;
        }
        self.object_epoch = self.object_epoch.wrapping_add(1);
        if matches!(self.obj(id), Some(Obj::Tex(_) | Obj::Srv(_) | Obj::Uav(_))) {
            self.texture_epoch = self.texture_epoch.wrapping_add(1);
        }
        if self.used(id) {
            if *PERF_DIAGNOSTICS {
                self.perf.flush_destroy += 1;
            }
            self.flush();
        }
        if let Some(o) = self.objs.get_mut(id as usize).and_then(|o| o.take()) {
            match *o {
                Obj::State(_) => {
                    self.nearest.remove(&id);
                }
                Obj::Tex(t) => {
                    self.bc_live.remove(&id);
                    t.tex.destroy();
                }
                Obj::Buf(b) => {
                    if let Some(g) = b.gpu {
                        g.destroy();
                    }
                }
                Obj::Query(q) => {
                    self.live_queries.remove(&q.addr);
                }
                _ => {}
            }
        }
    }
    fn is_bound(&self, id: u32) -> bool {
        let s = &self.s;
        s.layout == id
            || s.blend.0 == id
            || s.dss.0 == id
            || s.rs == id
            || s.ib.0 == id
            || s.shader.contains(&id)
            || s.vb.iter().any(|v| v.buf == id)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_texture(
        &mut self,
        id: u32,
        dim: u32,
        w: u32,
        h: u32,
        d: u32,
        mips: u32,
        array: u32,
        dxgi: u32,
        bind: u32,
        samples: u32,
    ) {
        let mut m = map_format(dxgi, bind);
        let packed_unorm = dxgi == 11;
        let mut half = 0;
        if !packed_unorm
            && F32_HALF.load(Ordering::Relaxed)
            && bind & BIND_SRV != 0
            && bind & BIND_UAV == 0
        {
            if let Some((h, n)) = half_of(m.format) {
                m.format = h;
                m.views.clear();
                half = n;
            }
        }
        let mut usage = TextureUsages::COPY_SRC | TextureUsages::COPY_DST;
        if bind & BIND_SRV != 0 {
            usage |= TextureUsages::TEXTURE_BINDING;
        }
        if packed_unorm {
            // The BC1 pack compute pass must sample the float backing even
            // when the D3D guest declared only a render-target binding.
            usage |= TextureUsages::TEXTURE_BINDING;
            log_once(
                "unorm16-float-backend",
                "DXGI RGBA16_UNORM uses float32 RT + GPU quantization for BC1; native wgpu 30 has no tier1 render feature",
            );
        }
        if bind & (BIND_RT | BIND_DS) != 0 {
            usage |= TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING;
        }
        if bind & BIND_UAV != 0 {
            usage |= TextureUsages::STORAGE_BINDING;
        }
        if bind & (BIND_SRV | BIND_RT | BIND_DS | BIND_UAV) == 0 {
            usage |= TextureUsages::TEXTURE_BINDING;
        }
        let samples = samples.max(1);
        if samples > 1 {
            usage &= !(TextureUsages::COPY_SRC
                | TextureUsages::COPY_DST
                | TextureUsages::STORAGE_BINDING);
        }

        let allowed = self
            .adapter
            .get_texture_format_features(m.format)
            .allowed_usages;
        usage &= allowed | TextureUsages::COPY_SRC | TextureUsages::COPY_DST;
        let dimension = match dim {
            3 => TextureDimension::D3,
            1 => TextureDimension::D1,
            _ => TextureDimension::D2,
        };
        let astc = BC1_ASTC.load(Ordering::Relaxed)
            && matches!(
                m.bc,
                Some(TextureFormat::Bc1RgbaUnorm | TextureFormat::Bc1RgbaUnormSrgb)
            )
            && dimension == TextureDimension::D2
            && samples == 1
            && w % 4 == 0
            && h % 4 == 0
            && bind & (BIND_RT | BIND_DS | BIND_UAV) == 0;
        if astc {
            let srgb = m.bc == Some(TextureFormat::Bc1RgbaUnormSrgb);
            let (lin, gam) = (
                TextureFormat::Astc {
                    block: AstcBlock::B4x4,
                    channel: AstcChannel::Unorm,
                },
                TextureFormat::Astc {
                    block: AstcBlock::B4x4,
                    channel: AstcChannel::UnormSrgb,
                },
            );
            m.format = if srgb { gam } else { lin };
            if !m.views.is_empty() {
                m.views = vec![if srgb { lin } else { gam }];
            }
            usage &=
                TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC | TextureUsages::COPY_DST;
        }
        let skip = u32::from(
            !astc
                && m.bc.is_some()
                && dimension == TextureDimension::D2
                && samples == 1
                && mips >= 2
                && bind & (BIND_RT | BIND_DS | BIND_UAV) == 0
                && w.min(h) >= 512
                // Chromium retains the top BC mip by default. Native-only
                // unconditional mip dropping loses important character/
                // terrain texture detail. Low-memory opt-in is separate.
                && std::env::var_os("MUGUET_LOW_MIPS").is_some()
                && std::env::var_os("MUGUET_FULL_MIPS").is_none(),
        );
        let (w, h, mips) = (w >> skip, h >> skip, mips - skip);
        let size = Extent3d {
            width: w.max(1),
            height: if dim == 1 { 1 } else { h.max(1) },
            depth_or_array_layers: if dim == 3 { d.max(1) } else { array.max(1) },
        };
        let views = m.views.clone();
        let desc = TextureDescriptor {
            label: None,
            size,
            mip_level_count: mips.max(1),
            sample_count: samples,
            dimension,
            format: m.format,
            usage,
            view_formats: &views,
        };
        let bc_src =
            m.bc.or(if is_bc(m.format) {
                Some(m.format)
            } else {
                None
            })
            .map(|f| f.remove_srgb_suffix());
        if let Some(f) = bc_src {
            let (layers, mut packed, mut expanded) =
                (size.depth_or_array_layers as u64, 0u64, 0u64);
            let bb = f.block_copy_size(None).unwrap_or(16) as u64;
            let px = if m.bc.is_some() {
                m.format.block_copy_size(None).unwrap_or(4) as u64
            } else {
                0
            };
            for k in 0..mips.max(1) {
                let (mw, mh) = (
                    (size.width >> k).max(1) as u64,
                    (size.height >> k).max(1) as u64,
                );
                packed += mw.div_ceil(4) * mh.div_ceil(4) * bb * layers;
                expanded += if astc {
                    mw.div_ceil(4) * mh.div_ceil(4) * 16 * layers
                } else {
                    mw * mh * px * layers
                };
            }
            self.bc_live.insert(id, (f, packed, expanded));
        }
        let tex = match self.scoped(&format!("createTexture id={id} dim={dim} {}x{}x{} mips={mips} dxgi={dxgi} bind=0x{bind:x} samples={samples} -> {:?} usage {:?}", size.width, size.height, size.depth_or_array_layers, m.format, usage), |d| d.create_texture(&desc)) { Some(t) => t, None => return };
        if packed_unorm {
            PACKED_UNORM_TEXTURES.fetch_add(1, Ordering::Relaxed);
        }
        self.set_obj(
            id,
            Obj::Tex(Tex {
                tex,
                desc: TexDesc {
                    w: size.width,
                    h: size.height,
                    d: size.depth_or_array_layers,
                    mips: mips.max(1),
                    samples,
                    dim: dimension,
                    skip,
                },
                format: m.format,
                views: HashMap::new(),
                a8: m.a8,
                packed_unorm,
                bc: m.bc,
                half,
                enc: 0,
                in_bg: false,
                proxy_depth: None,
                proxy_stencil: None,
                proxy_fdepth: None,
                proxy_half: None,
                blit_bg: None,
                mip_passes: None,
                astc,
                writes: 0,
                first_bytes: None,
            }),
        );
    }

    fn create_buffer(&mut self, id: u32, size: u32, bind: u32, misc: u32, stride: u32) {
        let size = size as u64;
        let mut b = Buf {
            size,
            stride,
            gpu: None,
            bytes: 0,
            shadow: None,
            version: 0,
            enc: 0,
            in_bg: false,
            counter: None,
        };
        if bind & 4 != 0 {
            b.shadow = Some(vec![0u8; size as usize]);
        }
        let mut usage = BufferUsages::COPY_DST | BufferUsages::COPY_SRC;
        if bind & 1 != 0 {
            usage |= BufferUsages::VERTEX;
        }
        if bind & 2 != 0 {
            usage |= BufferUsages::INDEX;
        }
        if bind & (8 | 0x80) != 0 {
            usage |= BufferUsages::STORAGE;
        }
        if misc & 0x10 != 0 {
            usage |= BufferUsages::INDIRECT;
        }
        if bind & (1 | 2 | 8 | 0x80) != 0 || misc & 0x10 != 0 {
            b.bytes = ((size + 3) & !3).max(4);
            b.gpu = Some(self.device.create_buffer(&BufferDescriptor {
                label: None,
                size: b.bytes,
                usage,
                mapped_at_creation: false,
            }));
        }
        self.set_obj(id, Obj::Buf(b));
    }

    fn upload_buffer(
        &mut self,
        id: u32,
        offset: u64,
        size: u64,
        data_addr: u64,
        no_overwrite: bool,
    ) {
        if self.buf(id).is_none() {
            return;
        }
        const RETAIN_LIMIT: usize = 1 << 20;
        let reusable = size <= RETAIN_LIMIT as u64;
        let mut data = if reusable {
            std::mem::take(&mut self.upload_snapshot)
        } else {
            Vec::new()
        };
        data.clear();
        data.extend_from_slice(self.bytes(data_addr, size));
        self.upload_buffer_snapshot(id, offset, &data, no_overwrite);
        if reusable && data.capacity() <= RETAIN_LIMIT {
            data.clear();
            self.upload_snapshot = data;
        }
    }

    fn upload_buffer_snapshot(&mut self, id: u32, offset: u64, data: &[u8], no_overwrite: bool) {
        let size = data.len() as u64;
        let used = self.used(id);
        let Some(b) = self.buf_mut(id) else { return };
        if let Some(sh) = b.shadow.as_mut() {
            if let Some(remaining) = sh.get_mut(offset as usize..) {
                let n = remaining.len().min(data.len());
                remaining[..n].copy_from_slice(&data[..n]);
            }
            b.version += 1;
        }
        let Some(g) = b.gpu.clone() else { return };
        if used {
            // A normal UpdateSubresource can also be represented as a GPU
            // copy ordered after previously encoded draws. Avoid queue
            // submission just to overwrite a vertex/index/storage buffer:
            // its old contents must stay visible to earlier commands, while
            // subsequent draws consume the new copy. This is the same
            // ordering already used for NO_OVERWRITE uploads.
            if self.stage_ordered_buffer_upload(&g, offset, data) {
                if *PERF_DIAGNOSTICS && !no_overwrite {
                    self.perf.staged_buffer_updates += 1;
                }
                return;
            }
            // Preserve legacy semantics for unaligned or oversized uploads.
            // These cannot use the bounded, four-byte-aligned staging ring.
            if *PERF_DIAGNOSTICS {
                self.perf.upload_fallback_flushes += 1;
            }
            self.flush();
        }
        let n = size & !3;
        if n > 0 {
            self.queue.write_buffer(&g, offset, &data[..n as usize]);
        }
        if size & 3 != 0 {
            let mut tail = [0u8; 4];
            tail[..(size - n) as usize].copy_from_slice(&data[n as usize..]);
            self.queue.write_buffer(&g, offset + n, &tail);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_texture(
        &mut self,
        id: u32,
        mip: u32,
        slice: u32,
        x: u32,
        y: u32,
        z: u32,
        w: u32,
        h: u32,
        d: u32,
        bpr: u32,
        rows: u32,
        size: u64,
        data_addr: u64,
    ) {
        if self.tex(id).is_none() {
            return;
        }
        if self.pending_clears.contains_key(&id) {
            self.materialize_clears(id);
            if *PERF_DIAGNOSTICS {
                self.perf.flush_texture_upload += 1;
            }
            self.flush();
        }
        if self.used(id) {
            if *PERF_DIAGNOSTICS {
                self.perf.flush_texture_upload += 1;
            }
            self.flush();
        }
        let t = self.tex_mut(id).unwrap();
        if mip < t.desc.skip {
            return;
        }
        let mip = mip - t.desc.skip;
        if let Some(p) = t.proxy_fdepth.as_mut() {
            p.dirty = true;
        }
        if let Some(p) = t.proxy_half.as_mut() {
            p.dirty = true;
        }
        let three = t.desc.dim == TextureDimension::D3;
        let (tex, a8, bc, half, astc, packed_unorm) =
            (t.tex.clone(), t.a8, t.bc, t.half, t.astc, t.packed_unorm);
        let small_format = t.format;
        if *TEXTURE_DIAGNOSTICS && w <= 8 && h <= 8 && d == 1 {
            let n = size.min(32).max(8);
            log_once(
                &format!("small{id}"),
                &format!(
                    "small texture upload id={id} {w}x{h} {small_format:?} bytes={:02x?}",
                    self.bytes(data_addr, n)
                ),
            );
        }
        if astc {
            let origin = Origin3d {
                x,
                y,
                z: if three { z } else { slice },
            };
            self.upload_bc1_astc(
                id,
                tex,
                mip,
                origin,
                w,
                h,
                d.max(1),
                bpr,
                rows.max(1),
                data_addr,
                size,
            );
            if let Some(t) = self.tex_mut(id) {
                t.writes = t.writes.saturating_add(1);
            }
            return;
        }
        // Avoid a second CPU copy of the guest's texture bytes when no
        // decompression/format conversion is required. wgpu stages the upload.
        let mut data = std::borrow::Cow::Borrowed(self.bytes(data_addr, size));
        let (mut bpr, mut rows, mut w, mut h) = (bpr, rows, w, h);
        if let Some(bc) = bc {
            let m = tex.size().mip_level_size(mip, tex.dimension());
            w = w.min(m.width.saturating_sub(x));
            h = h.min(m.height.saturating_sub(y));
            if w == 0 || h == 0 {
                return;
            }
            let (decoded, decoded_bpr) = bc_decode(bc, &data, bpr, rows.max(1), d.max(1), w, h);
            data = std::borrow::Cow::Owned(decoded);
            bpr = decoded_bpr;
            rows = h;
        }
        if packed_unorm {
            let out = unpack_rgba16_unorm(&data, w, h, d, bpr, rows);
            data = std::borrow::Cow::Owned(out);
            bpr = w * 16;
            rows = h;
        }
        if half != 0 {
            let row = w as usize * half;
            let layers = d.max(1) as usize;
            let mut out = Vec::with_capacity(row * 2 * h as usize * layers);
            for r in 0..h as usize * layers {
                let src = ((r / h as usize) * rows.max(1) as usize + r % h as usize) * bpr as usize;
                for i in 0..row {
                    let v = data
                        .get(src + i * 4..src + i * 4 + 4)
                        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                        .unwrap_or(0.0);
                    out.extend_from_slice(&f32_to_f16(v).to_le_bytes());
                }
            }
            data = std::borrow::Cow::Owned(out);
            bpr = (row * 2) as u32;
            rows = h;
        }
        if a8 {
            let mut out = vec![0u8; (w * h * 4) as usize];
            for r in 0..h as usize {
                for c in 0..w as usize {
                    out[(r * w as usize + c) * 4 + 3] =
                        data.get(r * bpr as usize + c).copied().unwrap_or(0);
                }
            }
            data = std::borrow::Cow::Owned(out);
            bpr = w * 4;
        }
        self.queue.write_texture(
            TexelCopyTextureInfo {
                texture: &tex,
                mip_level: mip,
                origin: Origin3d {
                    x,
                    y,
                    z: if three { z } else { slice },
                },
                aspect: TextureAspect::All,
            },
            &data,
            TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bpr),
                rows_per_image: Some(rows.max(1)),
            },
            Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: d.max(1),
            },
        );
        let first_bytes = if w <= 8 && h <= 8 {
            Some(data.iter().copied().take(16).collect())
        } else {
            None
        };
        if let Some(t) = self.tex_mut(id) {
            t.writes = t.writes.saturating_add(1);
            if t.first_bytes.is_none() {
                t.first_bytes = first_bytes;
            }
        }
    }

    const ASTC_BATCH_JOBS: usize = 1024;
    const ASTC_BATCH_BYTES: usize = 32 << 20;
    const ASTC_JOBS_PER_SUBMIT: u32 = 4096;

    fn upload_bc1_astc(
        &mut self,
        id: u32,
        tex: Texture,
        mip: u32,
        origin: Origin3d,
        w: u32,
        h: u32,
        layers: u32,
        bpr: u32,
        rows: u32,
        data_addr: u64,
        size: u64,
    ) {
        let m = tex.size().mip_level_size(mip, tex.dimension());
        let (w, h) = (
            w.min(m.width.saturating_sub(origin.x)),
            h.min(m.height.saturating_sub(origin.y)),
        );
        if w == 0 || h == 0 {
            return;
        }
        if origin.x % 4 != 0 || origin.y % 4 != 0 {
            log_once("astcorigin", "BC1 upload not on a block boundary: skipped");
            return;
        }
        let (bx, by) = (w.div_ceil(4), h.div_ceil(4));
        let row = (bx * 8) as usize;
        let src_word = (self.astc_src.len() / 4) as u32;
        let base = self.astc_src.len();
        self.astc_src.resize(base + row * (by * layers) as usize, 0);
        let data: &[u8] =
            unsafe { std::slice::from_raw_parts(self.base.add(data_addr as usize), size as usize) };
        for z in 0..layers {
            for r in 0..by {
                let from = ((z * rows + r) * bpr) as usize;
                let to = base + ((z * by + r) as usize) * row;
                if let Some(src) = data.get(from..from + row) {
                    self.astc_src[to..to + row].copy_from_slice(src);
                }
            }
        }
        let dst_row = (bx * 16).div_ceil(256) * 256;
        let dst_byte = self.astc_dst_bytes;
        self.astc_dst_bytes += (dst_row * by * layers) as u64;
        let first_block = self.astc_blocks;
        self.astc_blocks += bx * by * layers;
        self.astc_jobs.push(AstcJob {
            tex_id: id,
            tex,
            mip,
            origin,
            bx,
            by,
            layers,
            dst_row,
            src_word,
            dst_byte,
            first_block,
        });
        self.astc_pending.insert(id);
        if self.astc_jobs.len() >= Self::ASTC_BATCH_JOBS
            || self.astc_src.len() >= Self::ASTC_BATCH_BYTES
        {
            self.flush_astc();
            if self.astc_in_encoder >= Self::ASTC_JOBS_PER_SUBMIT {
                self.flush();
            }
        }
    }

    fn flush_astc(&mut self) {
        if self.astc_jobs.is_empty() {
            return;
        }
        let jobs = std::mem::take(&mut self.astc_jobs);
        let mut src = std::mem::take(&mut self.astc_src);
        src.resize(src.len().div_ceil(4) * 4, 0);
        let (dst_bytes, blocks) = (self.astc_dst_bytes, self.astc_blocks);
        self.astc_dst_bytes = 0;
        self.astc_blocks = 0;
        self.astc_pending.clear();
        if self.bc1_astc.is_none() {
            let module = self.device.create_shader_module(ShaderModuleDescriptor {
                label: Some("bc1_astc"),
                source: ShaderSource::Wgsl(include_str!("bc1_astc.wgsl").into()),
            });
            self.bc1_astc = Some(
                self.device
                    .create_compute_pipeline(&ComputePipelineDescriptor {
                        label: Some("bc1_astc"),
                        layout: None,
                        module: &module,
                        entry_point: Some("main"),
                        compilation_options: Default::default(),
                        cache: None,
                    }),
            );
        }
        let pipe = self.bc1_astc.clone().unwrap();
        let table: Vec<u8> = jobs
            .iter()
            .flat_map(|j| {
                [
                    j.first_block,
                    j.bx,
                    j.by,
                    j.layers,
                    j.src_word,
                    (j.dst_byte / 4) as u32,
                    j.dst_row / 4,
                    0,
                ]
            })
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let src_buf = self.device.create_buffer_init(&util::BufferInitDescriptor {
            label: Some("bc1 blocks"),
            contents: &src,
            usage: BufferUsages::STORAGE,
        });
        let dst_buf = self.device.create_buffer(&BufferDescriptor {
            label: Some("astc blocks"),
            size: dst_bytes.max(16),
            usage: BufferUsages::STORAGE | BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let job_buf = self.device.create_buffer_init(&util::BufferInitDescriptor {
            label: Some("astc jobs"),
            contents: &table,
            usage: BufferUsages::STORAGE,
        });
        let bg = self.device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &pipe.get_bind_group_layout(0),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: src_buf.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: dst_buf.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: job_buf.as_entire_binding(),
                },
            ],
        });
        let groups = blocks.div_ceil(64);
        let gx = groups.min(65535);
        let gy = groups.div_ceil(gx);
        self.end_pass();
        let enc = self.encoder();
        {
            let mut c = enc.begin_compute_pass(&ComputePassDescriptor::default());
            c.set_pipeline(&pipe);
            c.set_bind_group(0, &bg, &[]);
            c.dispatch_workgroups(gx, gy, 1);
        }
        for j in &jobs {
            enc.copy_buffer_to_texture(
                TexelCopyBufferInfo {
                    buffer: &dst_buf,
                    layout: TexelCopyBufferLayout {
                        offset: j.dst_byte,
                        bytes_per_row: Some(j.dst_row),
                        rows_per_image: Some(j.by),
                    },
                },
                TexelCopyTextureInfo {
                    texture: &j.tex,
                    mip_level: j.mip,
                    origin: j.origin,
                    aspect: TextureAspect::All,
                },
                Extent3d {
                    width: j.bx * 4,
                    height: j.by * 4,
                    depth_or_array_layers: j.layers,
                },
            );
        }
        for j in &jobs {
            self.use_tex(j.tex_id);
        }
        self.astc_in_encoder += jobs.len() as u32;
    }

    fn create_shader(&mut self, p: u64) {
        let id = self.u(p);
        let stage = self.u(p + 1);
        let hash = format!("{:08x}{:08x}", self.u(p + 3), self.u(p + 2));
        crate::remote::prefetch_shader(&hash);
        if *SHADER_AWARE_WARMUP && self.warm_seen.insert(hash.clone()) {
            if let Some(recipes) = self.warm_waiting.remove(&hash) {
                for (id, recipe) in recipes {
                    self.schedule_warm_recipe(id, recipe);
                }
            }
        }
        let nin = self.u(p + 4) as u64;
        let sig = (0..nin)
            .map(|i| SigEl {
                sem: self.u(p + 5 + i * 4),
                idx: self.u(p + 6 + i * 4),
                reg: self.u(p + 7 + i * 4),
            })
            .collect();
        self.set_obj(
            id,
            Obj::Shader(ShaderObj {
                stage,
                hash,
                sig,
                program: None,
            }),
        );
    }

    fn create_layout(&mut self, p: u64) {
        let id = self.u(p);
        let n = self.u(p + 1) as u64;
        let els: Vec<El> = (0..n)
            .map(|i| {
                let q = p + 2 + i * 7;
                El {
                    sem: self.u(q),
                    idx: self.u(q + 1),
                    fmt: self.u(q + 2),
                    slot: self.u(q + 3),
                    offset: self.u(q + 4),
                    cls: self.u(q + 5),
                }
            })
            .collect();
        let mut slots = Vec::new();
        let mut seen = 0u32;
        for e in &els {
            if e.slot < 32 && (seen >> e.slot) & 1 == 0 {
                seen |= 1 << e.slot;
                slots.push((e.slot, e.cls));
            }
        }
        let stable = layout_stable(&els, &slots);
        self.set_obj(id, Obj::Layout(Rc::new(LayoutObj { els, slots, stable })));
    }

    fn create_state(&mut self, p: u64, n: u64) {
        let id = self.u(p);
        let kind = self.u(p + 1);
        let words: Vec<u32> = (2..n).map(|i| self.u(p + i)).collect();
        let sampler = if kind == 3 {
            Some(self.make_sampler(&words))
        } else {
            None
        };
        let stable = stable_hash(&words);
        self.set_obj(
            id,
            Obj::State(Rc::new(StateObj {
                words,
                sampler,
                stable,
            })),
        );
    }

    fn make_sampler(&self, w: &[u32]) -> Sampler {
        let g = |i: usize| w.get(i).copied().unwrap_or(0);
        let filter = g(0);
        let aniso = (filter & 0x7f) == 0x55;
        let lin = |b: bool| {
            if b {
                FilterMode::Linear
            } else {
                FilterMode::Nearest
            }
        };
        let lin_m = |b: bool| {
            if b {
                MipmapFilterMode::Linear
            } else {
                MipmapFilterMode::Nearest
            }
        };
        let lod_min = wf(g(11)).max(0.0);
        let mut lod_max = wf(g(12)).clamp(0.0, 32.0);
        if lod_max < lod_min {
            lod_max = lod_min;
        }
        let mut d = SamplerDescriptor {
            label: None,
            address_mode_u: address(g(1)),
            address_mode_v: address(g(2)),
            address_mode_w: address(g(3)),
            mag_filter: lin((filter >> 2) & 1 != 0),
            min_filter: lin((filter >> 4) & 1 != 0),
            mipmap_filter: lin_m(filter & 1 != 0),
            lod_min_clamp: lod_min,
            lod_max_clamp: lod_max,
            compare: if filter & 0x80 != 0 {
                Some(cmp(g(6)).unwrap_or(CompareFunction::Always))
            } else {
                None
            },
            anisotropy_clamp: 1,
            border_color: None,
        };
        if aniso {
            d.mag_filter = FilterMode::Linear;
            d.min_filter = FilterMode::Linear;
            d.mipmap_filter = MipmapFilterMode::Linear;
            d.anisotropy_clamp = g(5).clamp(1, 16) as u16;
        }
        self.device.create_sampler(&d)
    }

    fn create_view(&mut self, p: u64, uav: bool) {
        let v = ViewObj {
            res: self.u(p + 2),
            is_buf: self.u(p + 1) == 1,
            fmt: self.u(p + 3),
            vdim: self.u(p + 4),
            a: self.u(p + 5),
            b: self.u(p + 6),
            c: self.u(p + 7),
            d: self.u(p + 8),
            views: HashMap::new(),
        };
        let id = self.u(p);
        self.set_obj(id, if uav { Obj::Uav(v) } else { Obj::Srv(v) });
    }

    fn shader_program(&mut self, id: u32) -> Option<Rc<Program>> {
        let (hash, stage) = match self.obj(id) {
            Some(Obj::Shader(s)) => {
                if let Some(p) = &s.program {
                    return Some(p.clone());
                }
                (s.hash.clone(), s.stage)
            }
            _ => return None,
        };
        let prog = self.warm_program(&hash, stage);
        if let Some(Obj::Shader(s)) = self.obj_mut(id) {
            // A failed network fetch is not a permanent shader failure.
            s.program = prog.clone();
        }
        prog
    }

    fn load_program(&mut self, hash: &str, stage: u32) -> Option<Rc<Program>> {
        self.load_map_program(hash, stage, false)
    }

    fn load_map_program(&mut self, hash: &str, stage: u32, pause: bool) -> Option<Rc<Program>> {
        let rec = self.shader_index.get(hash);
        let ok = rec
            .and_then(|r| r.get("ok"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let label = rec
            .map(|r| {
                format!(
                    "{}::{}",
                    r["effect"].as_str().unwrap_or("?"),
                    r["program"].as_str().unwrap_or("?")
                )
            })
            .unwrap_or_else(|| hash.to_string());
        if !ok {
            log_once(
                &format!("noshader{hash}"),
                &format!(
                    "no WGSL for {} shader {hash} ({label})",
                    ["vs", "ps", "cs"].get(stage as usize).unwrap_or(&"?")
                ),
            );
            return None;
        }
        let source = match crate::remote::shader_text(&self.shader_dir, hash, false) {
            Ok(s) => s,
            Err(e) => {
                log_once(
                    &format!("nosrc{hash}"),
                    &format!("shader source {hash}: {e}"),
                );
                return None;
            }
        };
        // These translated shaders need the same compatibility corrections as
        // the WebGPU renderer. Parse bindings only after replacing the source.
        let source = match label.as_str() {
            "im::PS_BlitDepthToAlpha" if !pause => include_str!("minimap_alpha.wgsl").to_string(),
            "radar::PS_TexturedUnlitAA" => radar_compat(&source)?,
            _ => source,
        };
        // Insert the diagnostic at the fragment entry's *return*, not at
        // the start of main_inner. The original probe was overwritten by
        // later shader operations and could not isolate the true failure.
        let source = if stage == 1
            && label.to_ascii_lowercase().contains("ped")
            && label.contains("PS_DeferredPedTextured")
            && std::env::var("MUGUET_PED_DEBUG_ALBEDO").as_deref() == Ok("1")
        {
            match debug_ped_gbuffer_albedo(&source) {
                Some(changed) => {
                    log_once(
                        "ped-gbuffer-magenta",
                        "DIAGNOSTIC: GTA ped G-buffer albedo set to magenta after material calculations",
                    );
                    changed
                }
                None => source,
            }
        } else {
            source
        };
        let (source, clip_locs) =
            if stage == 0 && !self.device.features().contains(Features::CLIP_DISTANCES) {
                match lower_clip_distances(&source) {
                    Some(lowered) => lowered,
                    None => {
                        log_once(
                            &format!("clip-{hash}"),
                            &format!("unsupported clip-distance output in shader {label}"),
                        );
                        return None;
                    }
                }
            } else {
                (source, Vec::new())
            };
        let (text, mut pack) = pack_uniforms(&source);
        if *SHARED_UNIFORM_LAYOUTS {
            if let Some(pack) = pack.as_mut() {
                pack.layout_id = intern_uniform_layout(&mut self.uniform_layouts, pack);
            }
        }
        let module = self.scoped(&format!("shader {label}"), |d| {
            d.create_shader_module(ShaderModuleDescriptor {
                label: Some(&label),
                source: ShaderSource::Wgsl(text.as_str().into()),
            })
        })?;
        let info = parse_wgsl(&text);
        let mut consts = None;
        if rec
            .and_then(|r| r.get("consts"))
            .map(|c| !c.is_null() && c != &serde_json::Value::Bool(false))
            .unwrap_or(false)
        {
            if let Ok(t) = crate::remote::shader_text(&self.shader_dir, hash, true) {
                let arr: Vec<serde_json::Value> = serde_json::from_str(&t).unwrap_or_default();
                let n = arr.len().max(1);
                let mut data = vec![0u32; n * 4];
                for (i, v) in arr.iter().enumerate() {
                    data[i * 4] = v
                        .as_i64()
                        .map(|x| x as u32)
                        .or_else(|| v.as_f64().map(|x| x as i64 as u32))
                        .unwrap_or(0);
                }
                let bytes: Vec<u8> = data.iter().flat_map(|x| x.to_le_bytes()).collect();
                let b = self.device.create_buffer(&BufferDescriptor {
                    label: None,
                    size: (bytes.len() as u64).max(16),
                    usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.queue.write_buffer(&b, 0, &bytes);
                consts = Some(b);
            }
        }
        let flat = RE_FLAT
            .captures_iter(&text)
            .filter_map(|m| m[1].parse().ok())
            .collect();
        let mut group_bindings: BTreeMap<u32, Vec<Binding>> = BTreeMap::new();
        for b in &info.bindings {
            group_bindings.entry(b.group).or_default().push(b.clone());
        }
        for v in group_bindings.values_mut() {
            v.sort_by_key(|b| b.binding);
        }
        let uid = self.uid();
        let vid = text.contains("vertex_index");
        let iid = text.contains("instance_index");
        let procedural_vertices = stage == 0 && RE_PROCEDURAL_VS.is_match(&text);
        let out_locs = if stage == 0 {
            locations_in(&text, true)
        } else {
            vec![]
        };
        let in_locs = if stage == 1 {
            locations_in(&text, false)
        } else {
            vec![]
        };
        let clip = text.contains("@builtin(clip_distances)") || !clip_locs.is_empty();
        let stable = stable_hash(&(hash, stage, pause));
        Some(Rc::new(Program {
            module,
            info,
            consts,
            pack,
            text,
            flat,
            group_bindings,
            depth_scan: std::cell::Cell::new([None; 3]),
            local_bg: RefCell::new(std::array::from_fn(|_| None)),
            variants: RefCell::new(HashMap::new()),
            label,
            uid,
            stable,
            hash: if pause {
                String::new()
            } else {
                hash.to_string()
            },
            vid,
            iid,
            procedural_vertices,
            out_locs,
            in_locs,
            clip,
            clip_locs,
        }))
    }

    fn variant(
        &self,
        prog: &Program,
        key: &str,
        make: impl FnOnce(&str) -> String,
    ) -> Option<ShaderModule> {
        if let Some(m) = prog.variants.borrow().get(key) {
            return m.clone();
        }
        let text = make(&prog.text);
        let label = format!("{} [{key}]", prog.label);
        let m = self.scoped(&format!("shader variant {label}"), |d| {
            d.create_shader_module(ShaderModuleDescriptor {
                label: Some(&label),
                source: ShaderSource::Wgsl(text.as_str().into()),
            })
        });
        prog.variants
            .borrow_mut()
            .insert(key.to_string(), m.clone());
        m
    }

    fn inter_stage_remap(
        &self,
        vs: &Program,
        ps: Option<&Program>,
    ) -> Option<(HashMap<u32, u32>, String, bool)> {
        let max = self
            .device
            .limits()
            .max_inter_stage_shader_variables
            .max(16);
        let lim = if vs.clip { max - 1 } else { max };
        if !vs.out_locs.iter().any(|&l| l >= lim) {
            return None;
        }
        let ins = ps.map(|p| p.in_locs.clone()).unwrap_or_default();
        let mut used: std::collections::HashSet<u32> = vs
            .out_locs
            .iter()
            .chain(ins.iter())
            .copied()
            .filter(|&l| l < lim)
            .collect();
        let mut map = HashMap::new();
        let mut free = 0;
        for &l in &vs.out_locs {
            if l < lim {
                continue;
            }
            while used.contains(&free) {
                free += 1;
            }
            if free >= lim {
                return None;
            }
            map.insert(l, free);
            used.insert(free);
        }
        let mut pairs: Vec<_> = map.iter().map(|(a, b)| format!("{a}>{b}")).collect();
        pairs.sort();
        let ps_hit = ins.iter().any(|l| map.contains_key(l));
        Some((map, pairs.join(","), ps_hit))
    }

    fn vertex_module(
        &self,
        vs: &Program,
        flat: &[u32],
        remap: Option<&(HashMap<u32, u32>, String, bool)>,
        minimap: bool,
    ) -> Option<ShaderModule> {
        if minimap && !vs.text.contains("o0 = vec4<f32>(v0.xyz, o0.w);") {
            log_once(
                "minimap_vertex",
                "unexpected minimap vertex shader; skipping mask",
            );
            return None;
        }
        if !minimap && flat.is_empty() && remap.is_none() {
            return Some(vs.module.clone());
        }
        let key = format!(
            "flat {}{}",
            flat.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(","),
            remap.map(|r| format!("|{}", r.1)).unwrap_or_default()
        );
        let key = format!("{key}{}", if minimap { "|minimap" } else { "" });
        self.variant(vs, &key, |text| {
            let text = if minimap {
                text.replace(
                    "o0 = vec4<f32>(v0.xyz, o0.w);",
                    "o0 = vec4<f32>(v0.x * 2.0 - 1.0, 1.0 - v0.y * 2.0, v0.z, o0.w);",
                )
            } else {
                text.to_string()
            };
            let t = RE_VS_LOC_MEMBER
                .replace_all(&text, |c: &regex::Captures| {
                    let loc: u32 = c[1].parse().unwrap_or(0);
                    if flat.contains(&loc) {
                        format!("@location({}u) @interpolate(flat){}", &c[1], &c[2])
                    } else {
                        c[0].to_string()
                    }
                })
                .into_owned();
            match remap {
                Some(r) => remap_locations(&t, true, &r.0),
                None => t,
            }
        })
    }

    fn pixel_module(
        &self,
        ps: &Program,
        a2c: bool,
        remap: Option<&(HashMap<u32, u32>, String, bool)>,
        clip_locs: &[u32],
    ) -> Option<ShaderModule> {
        let remap = remap.filter(|r| r.2 || !clip_locs.is_empty());
        if remap.is_none() && !a2c && clip_locs.is_empty() {
            return Some(ps.module.clone());
        }
        let key = format!(
            "{}{}|clip{:?}",
            remap.map(|r| format!("remap|{}", r.1)).unwrap_or_default(),
            if a2c { "|a2c" } else { "" },
            clip_locs
        );
        let source = clip_fragment(&ps.text, clip_locs)?;
        let m = self.variant(ps, &key, |_| {
            let mut t = source;
            if a2c {
                t = RE_MAIN_INNER
                    .replace(&t, "$1\n  if (o0.w < 0.5f) { discard; }")
                    .into_owned();
            }
            match remap {
                Some(r) => remap_locations(&t, false, &r.0),
                None => t,
            }
        });
        if m.is_none() && remap.is_none() && clip_locs.is_empty() {
            Some(ps.module.clone())
        } else {
            m
        }
    }

    fn layout_entry_masked(b: &Binding, stage: u32, mask: (u128, u128)) -> BindGroupLayoutEntry {
        let mut e = Self::layout_entry(b, stage);
        let bit = if b.binding < 128 {
            1u128 << b.binding
        } else {
            0
        };
        match &mut e.ty {
            BindingType::Texture {
                sample_type: TextureSampleType::Float { filterable },
                ..
            } if mask.0 & bit != 0 => *filterable = false,
            BindingType::Sampler(t) if mask.1 & bit != 0 && *t == SamplerBindingType::Filtering => {
                *t = SamplerBindingType::NonFiltering
            }
            _ => {}
        }
        e
    }

    fn layout_entry(b: &Binding, stage: u32) -> BindGroupLayoutEntry {
        let visibility = match stage {
            0 => ShaderStages::VERTEX,
            1 => ShaderStages::FRAGMENT,
            _ => ShaderStages::COMPUTE,
        };
        let ty = match b.kind {
            Kind::Uniform => BindingType::Buffer {
                ty: BufferBindingType::Uniform,
                has_dynamic_offset: b.binding != 15,
                min_binding_size: None,
            },
            Kind::Storage => BindingType::Buffer {
                ty: BufferBindingType::Storage { read_only: false },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            Kind::ReadOnlyStorage => BindingType::Buffer {
                ty: BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            Kind::Sampler => BindingType::Sampler(SamplerBindingType::Filtering),
            Kind::SamplerCmp => BindingType::Sampler(SamplerBindingType::Comparison),
            Kind::Texture => BindingType::Texture {
                sample_type: match b.sample {
                    Sample::Float => TextureSampleType::Float { filterable: true },
                    Sample::Unfilterable => TextureSampleType::Float { filterable: false },
                    Sample::Uint => TextureSampleType::Uint,
                    Sample::Sint => TextureSampleType::Sint,
                    Sample::Depth => TextureSampleType::Depth,
                },
                view_dimension: b.dim,
                multisampled: b.ms,
            },
            Kind::StorageTexture => BindingType::StorageTexture {
                access: b.access,
                format: b.format.unwrap_or(TextureFormat::Rgba8Unorm),
                view_dimension: b.dim,
            },
        };
        BindGroupLayoutEntry {
            binding: b.binding,
            visibility,
            ty,
            count: None,
        }
    }

    fn bgl_for(&mut self, prog: &Program, stage: u32, group: u32) -> (BindGroupLayout, u64) {
        let mask = self.unfilt.get(&prog.uid).copied().unwrap_or((0, 0));
        let key = (prog.uid, mask.0, stage, group);
        if let Some(b) = self.bgl_cache.get(&key) {
            return b.clone();
        }
        let entries: Vec<_> = prog
            .info
            .bindings
            .iter()
            .filter(|b| b.group == group)
            .map(|b| Self::layout_entry_masked(b, stage, mask))
            .collect();
        let bgl = self
            .device
            .create_bind_group_layout(&BindGroupLayoutDescriptor {
                label: None,
                entries: &entries,
            });
        let uid = self.uid();
        self.bgl_cache.insert(key, (bgl.clone(), uid));
        (bgl, uid)
    }
    fn empty_bgl(&mut self) -> (BindGroupLayout, u64) {
        if self.empty_bgl.is_none() {
            let b = self
                .device
                .create_bind_group_layout(&BindGroupLayoutDescriptor {
                    label: None,
                    entries: &[],
                });
            let uid = self.uid();
            self.empty_bgl = Some((b, uid));
        }
        self.empty_bgl.as_ref().unwrap().clone()
    }

    fn target_view(
        &mut self,
        id: u32,
        dxgi: u32,
        mip: u32,
        slice: u32,
    ) -> Option<(TextureView, TextureFormat)> {
        let t = self.tex(id)?;
        let fmt = if dxgi != 0 {
            map_format(dxgi, 0).format
        } else {
            t.format
        };
        let fmt = if is_depth(t.format) || t.half != 0 {
            t.format
        } else {
            fmt
        };
        if let Some(v) = t.views.get(&(fmt, mip, slice)) {
            return Some((v.clone(), fmt));
        }
        let three = t.desc.dim == TextureDimension::D3;
        let tex = t.tex.clone();
        let v = self.scoped("target view", |_| {
            tex.create_view(&TextureViewDescriptor {
                format: Some(fmt),
                dimension: Some(if three {
                    TextureViewDimension::D3
                } else {
                    TextureViewDimension::D2
                }),
                base_mip_level: mip,
                mip_level_count: Some(1),
                base_array_layer: if three { 0 } else { slice },
                array_layer_count: Some(1),
                ..Default::default()
            })
        })?;
        self.tex_mut(id)
            .unwrap()
            .views
            .insert((fmt, mip, slice), v.clone());
        Some((v, fmt))
    }

    fn mark_color_dirty(&mut self, id: u32) {
        if let Some(t) = self.tex_mut(id) {
            if let Some(p) = t.proxy_fdepth.as_mut() {
                p.dirty = true;
            }
            if let Some(p) = t.proxy_half.as_mut() {
                p.dirty = true;
            }
        }
    }
    fn mark_depth_dirty(&mut self, id: u32) {
        self.mark_ds_dirty(id, true, true);
    }
    fn mark_ds_dirty(&mut self, id: u32, depth: bool, stencil: bool) {
        if let Some(t) = self.tex_mut(id) {
            if depth {
                if let Some(p) = t.proxy_depth.as_mut() {
                    p.dirty = true;
                }
            }
            if stencil {
                if let Some(p) = t.proxy_stencil.as_mut() {
                    p.dirty = true;
                }
            }
        }
    }

    fn ensure_pass(&mut self) -> bool {
        // Only opcode 26 changes the attachment state; reset_state ends the
        // pass. Avoid serializing all 37 words for every unchanged draw.
        if self.pass.is_some() && !self.pass_targets_dirty {
            return true;
        }
        // Eight color targets (4 words each) plus five depth/stencil words.
        // This key is computed on every draw; keeping it inline avoids an
        // otherwise unconditional heap allocation in the render hot path.
        let mut key = smallvec::SmallVec::<[u32; 40]>::new();
        for r in &self.s.rt {
            key.extend([r.tex, r.mip, r.slice, r.fmt]);
        }
        let d = &self.s.ds;
        key.extend([d.tex, d.mip, d.slice, d.fmt, d.flags]);
        if self.pass.is_some() && self.pass_key.as_ref() == Some(&key) {
            self.pass_targets_dirty = false;
            return true;
        }
        self.end_pass();
        let mut colors: smallvec::SmallVec<[Option<(TextureView, TextureFormat)>; 8]> =
            smallvec::SmallVec::new();
        let mut samples = 1;
        let mut any = false;
        let (mut pw, mut ph) = (1, 1);
        for i in 0..8 {
            let r = self.s.rt[i];
            if r.tex == 0 || self.tex(r.tex).is_none() {
                colors.push(None);
                continue;
            }
            match self.target_view(r.tex, r.fmt, r.mip, r.slice) {
                Some(v) => {
                    self.mark_color_dirty(r.tex);
                    let t = self.tex(r.tex).unwrap();
                    samples = t.desc.samples;
                    pw = (t.desc.w >> r.mip).max(1);
                    ph = (t.desc.h >> r.mip).max(1);
                    colors.push(Some(v));
                    any = true;
                    self.use_tex(r.tex);
                }
                None => colors.push(None),
            }
        }
        while matches!(colors.last(), Some(None)) {
            colors.pop();
        }
        let ds = self.s.ds;
        let mut ds_att = None;
        let mut ds_format = None;
        let (ro_d, ro_s) = (ds.flags & 1 != 0, ds.flags & 2 != 0);
        if ds.tex != 0 && self.tex(ds.tex).is_some() {
            if let Some((v, f)) = self.target_view(ds.tex, 0, ds.mip, ds.slice) {
                self.mark_ds_dirty(ds.tex, !ro_d, !ro_s);
                let t = self.tex(ds.tex).unwrap();
                ds_format = Some(f);
                samples = t.desc.samples;
                if !self.s.rt.iter().any(|r| r.tex != 0) {
                    pw = (t.desc.w >> ds.mip).max(1);
                    ph = (t.desc.h >> ds.mip).max(1);
                }
                ds_att = Some((v, f));
                any = true;
                self.use_tex(ds.tex);
            }
        }
        if !any {
            return false;
        }

        if (ro_d || ro_s) && ds_att.is_some() && self.pending_clears.contains_key(&ds.tex) {
            self.materialize_clears(ds.tex);
        }

        let take = |me: &mut Self, tex: u32, mip: u32, slice: u32| -> Option<PendingClear> {
            let list = me.pending_clears.get_mut(&tex)?;
            let i = list.iter().position(|e| e.0 == mip && e.1 == slice)?;
            let c = list.swap_remove(i).2;
            if list.is_empty() {
                me.pending_clears.remove(&tex);
            }
            me.clears_folded += 1;
            Some(c)
        };
        let mut color_loads = smallvec::SmallVec::<[LoadOp<Color>; 8]>::new();
        for (i, c) in colors.iter().enumerate() {
            let r = self.s.rt[i];
            let load = match c {
                Some(_) => match take(self, r.tex, r.mip, r.slice) {
                    Some(pc) => pc.color.map(LoadOp::Clear).unwrap_or(LoadOp::Load),
                    None => LoadOp::Load,
                },
                None => LoadOp::Load,
            };
            color_loads.push(load);
        }
        let ds_clear = if ds_att.is_some() {
            take(self, ds.tex, ds.mip, ds.slice)
        } else {
            None
        };
        let color_atts: smallvec::SmallVec<[Option<RenderPassColorAttachment>; 8]> = colors
            .iter()
            .zip(&color_loads)
            .map(|(c, load)| {
                c.as_ref().map(|(v, _)| RenderPassColorAttachment {
                    view: v,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: *load,
                        store: StoreOp::Store,
                    },
                })
            })
            .collect();
        let dsa = ds_att
            .as_ref()
            .map(|(v, f)| RenderPassDepthStencilAttachment {
                view: v,
                depth_ops: if ro_d {
                    None
                } else {
                    Some(Operations {
                        load: ds_clear
                            .and_then(|c| c.depth)
                            .map(LoadOp::Clear)
                            .unwrap_or(LoadOp::Load),
                        store: StoreOp::Store,
                    })
                },
                stencil_ops: if has_stencil(*f) && !ro_s {
                    Some(Operations {
                        load: ds_clear
                            .and_then(|c| c.stencil)
                            .map(LoadOp::Clear)
                            .unwrap_or(LoadOp::Load),
                        store: StoreOp::Store,
                    })
                } else {
                    None
                },
            });
        let occ = self.occlusion_set.clone();
        let pass = self
            .encoder()
            .begin_render_pass(&RenderPassDescriptor {
                label: None,
                color_attachments: &color_atts,
                depth_stencil_attachment: dsa,
                timestamp_writes: None,
                occlusion_query_set: occ.as_ref(),
                multiview_mask: None,
            })
            .forget_lifetime();
        self.pass = Some(pass);
        self.passes += 1;
        self.pass_key = Some(key);
        self.pass_targets_dirty = false;
        self.pdirty = true;
        self.pass_info = Some(PassInfo::new(
            colors.iter().map(|c| c.as_ref().map(|x| x.1)).collect(),
            samples,
            ds_format,
            ds_att.is_some() && ro_d,
            ds_att.is_some() && ro_s,
            pw,
            ph,
        ));
        self.pass_st = PassSt::default();
        self.begin_occlusion_in_pass();
        for i in 0..colors.len() {
            let id = self.s.rt[i].tex;
            if id != 0 {
                if let Some(t) = self.tex_mut(id) {
                    t.writes = t.writes.saturating_add(1);
                }
            }
        }
        if ds_att.is_some() {
            let id = self.s.ds.tex;
            if id != 0 {
                if let Some(t) = self.tex_mut(id) {
                    t.writes = t.writes.saturating_add(1);
                }
            }
        }
        true
    }

    fn proxy_pipeline(&mut self, kind: &'static str) -> RenderPipeline {
        if let Some(p) = self.proxy_pipelines.get(kind) {
            return p.clone();
        }
        let code = if kind == "depth" {
            "@group(0) @binding(0) var src: texture_depth_2d;
             @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f { var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return vec4f(p[i], 0, 1); }
             @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f { return vec4f(textureLoad(src, vec2i(pos.xy), 0), 0, 0, 1); }"
        } else {
            "@group(0) @binding(0) var src: texture_2d<u32>;
             @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f { var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return vec4f(p[i], 0, 1); }
             @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4<u32> { let s = textureLoad(src, vec2i(pos.xy), 0).x; return vec4<u32>(s, s, 0u, 1u); }"
        };
        let module = self.device.create_shader_module(ShaderModuleDescriptor {
            label: None,
            source: ShaderSource::Wgsl(code.into()),
        });
        let fmt = if kind == "depth" {
            TextureFormat::R32Float
        } else {
            STENCIL_PROXY
        };
        let pl = self.simple_pipeline(&module, Some(fmt), None);
        self.proxy_pipelines.insert(kind, pl.clone());
        pl
    }

    fn simple_pipeline(
        &self,
        module: &ShaderModule,
        color: Option<TextureFormat>,
        depth: Option<DepthStencilState>,
    ) -> RenderPipeline {
        let targets = [color.map(|f| ColorTargetState {
            format: f,
            blend: None,
            write_mask: ColorWrites::ALL,
        })];
        self.device
            .create_render_pipeline(&RenderPipelineDescriptor {
                label: None,
                layout: None,
                vertex: VertexState {
                    module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: PrimitiveState::default(),
                depth_stencil: depth,
                multisample: MultisampleState::default(),
                fragment: Some(FragmentState {
                    module,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: if color.is_some() { &targets } else { &[] },
                }),
                multiview_mask: None,
                cache: None,
            })
    }

    fn depth_proxy(&mut self, id: u32, stencil: bool) -> Option<(Texture, TextureFormat)> {
        self.materialize_clears(id);
        let pl = self.proxy_pipeline(if stencil { "stencil" } else { "depth" });
        let (desc, tex) = {
            let t = self.tex(id)?;
            (t.desc, t.tex.clone())
        };
        let dev = self.device.clone();
        let t = self.tex_mut(id).unwrap();
        let slot = if stencil {
            &mut t.proxy_stencil
        } else {
            &mut t.proxy_depth
        };
        if slot.is_none() {
            let fmt = if stencil {
                STENCIL_PROXY
            } else {
                TextureFormat::R32Float
            };
            let ptex = dev.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: desc.w,
                    height: desc.h,
                    depth_or_array_layers: desc.d,
                },
                mip_level_count: desc.mips,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: fmt,
                usage: TextureUsages::TEXTURE_BINDING | TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let mut passes = Vec::new();
            for mip in 0..desc.mips {
                for layer in 0..desc.d {
                    let src = tex.create_view(&TextureViewDescriptor {
                        dimension: Some(TextureViewDimension::D2),
                        base_mip_level: mip,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        aspect: if stencil {
                            TextureAspect::StencilOnly
                        } else {
                            TextureAspect::DepthOnly
                        },
                        ..Default::default()
                    });
                    let dst = ptex.create_view(&TextureViewDescriptor {
                        base_mip_level: mip,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        dimension: Some(TextureViewDimension::D2),
                        ..Default::default()
                    });
                    let bg = dev.create_bind_group(&BindGroupDescriptor {
                        label: None,
                        layout: &pl.get_bind_group_layout(0),
                        entries: &[BindGroupEntry {
                            binding: 0,
                            resource: BindingResource::TextureView(&src),
                        }],
                    });
                    passes.push((dst, bg));
                }
            }
            *slot = Some(Box::new(Proxy {
                tex: ptex,
                format: fmt,
                dirty: true,
                passes,
            }));
        }
        let px = slot.as_mut().unwrap();
        let out = (px.tex.clone(), px.format);
        if px.dirty {
            px.dirty = false;
            let passes: Vec<_> = px
                .passes
                .iter()
                .map(|(v, b)| (v.clone(), b.clone()))
                .collect();
            self.end_pass();
            let enc = self.encoder();
            for (dst, bg) in &passes {
                let mut p = enc.begin_render_pass(&RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: dst,
                        depth_slice: None,
                        resolve_target: None,
                        ops: Operations {
                            load: LoadOp::Clear(Color::BLACK),
                            store: StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                p.set_pipeline(&pl);
                p.set_bind_group(0, bg, &[]);
                p.draw(0..3, 0..1);
            }
            self.use_tex(id);
        }
        Some(out)
    }

    fn float_to_depth_proxy(&mut self, id: u32) -> Option<(Texture, TextureFormat)> {
        self.materialize_clears(id);
        if self.f2d_pipeline.is_none() {
            let module = self.device.create_shader_module(ShaderModuleDescriptor { label: None, source: ShaderSource::Wgsl(
                "@group(0) @binding(0) var src: texture_2d<f32>;
                 @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f { var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return vec4f(p[i], 0, 1); }
                 @fragment fn fs(@builtin(position) pos: vec4f) -> @builtin(frag_depth) f32 { return textureLoad(src, vec2i(pos.xy), 0).x; }".into()) });
            let ds = DepthStencilState {
                format: TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(CompareFunction::Always),
                stencil: Default::default(),
                bias: Default::default(),
            };
            self.f2d_pipeline = Some(self.simple_pipeline(&module, None, Some(ds)));
        }
        let pl = self.f2d_pipeline.clone().unwrap();
        let (desc, tex) = {
            let t = self.tex(id)?;
            (t.desc, t.tex.clone())
        };
        let dev = self.device.clone();
        let t = self.tex_mut(id).unwrap();
        if t.proxy_fdepth.is_none() {
            let ptex = dev.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: desc.w,
                    height: desc.h,
                    depth_or_array_layers: desc.d,
                },
                mip_level_count: desc.mips,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::Depth32Float,
                usage: TextureUsages::TEXTURE_BINDING | TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let mut passes = Vec::new();
            for mip in 0..desc.mips {
                for layer in 0..desc.d {
                    let src = tex.create_view(&TextureViewDescriptor {
                        dimension: Some(TextureViewDimension::D2),
                        base_mip_level: mip,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        ..Default::default()
                    });
                    let dst = ptex.create_view(&TextureViewDescriptor {
                        base_mip_level: mip,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        dimension: Some(TextureViewDimension::D2),
                        ..Default::default()
                    });
                    let bg = dev.create_bind_group(&BindGroupDescriptor {
                        label: None,
                        layout: &pl.get_bind_group_layout(0),
                        entries: &[BindGroupEntry {
                            binding: 0,
                            resource: BindingResource::TextureView(&src),
                        }],
                    });
                    passes.push((dst, bg));
                }
            }
            t.proxy_fdepth = Some(Box::new(Proxy {
                tex: ptex,
                format: TextureFormat::Depth32Float,
                dirty: true,
                passes,
            }));
        }
        let px = t.proxy_fdepth.as_mut().unwrap();
        let out = (px.tex.clone(), px.format);
        if px.dirty {
            px.dirty = false;
            let passes: Vec<_> = px
                .passes
                .iter()
                .map(|(v, b)| (v.clone(), b.clone()))
                .collect();
            self.end_pass();
            let enc = self.encoder();
            for (dst, bg) in &passes {
                let mut p = enc.begin_render_pass(&RenderPassDescriptor {
                    label: None,
                    color_attachments: &[],
                    depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                        view: dst,
                        depth_ops: Some(Operations {
                            load: LoadOp::Clear(1.0),
                            store: StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                p.set_pipeline(&pl);
                p.set_bind_group(0, bg, &[]);
                p.draw(0..3, 0..1);
            }
            self.use_tex(id);
        }
        Some(out)
    }

    fn needs_half(&self, format: TextureFormat, b: &Binding) -> bool {
        b.sample == Sample::Float && F32_HALF.load(Ordering::Relaxed) && half_of(format).is_some()
    }

    fn half_proxy(&mut self, id: u32) -> Option<(Texture, TextureFormat)> {
        self.materialize_clears(id);
        let (desc, tex, format) = {
            let t = self.tex(id)?;
            (t.desc, t.tex.clone(), t.format)
        };
        if desc.dim == TextureDimension::D3 || desc.samples > 1 {
            return None;
        }
        let (half, _) = half_of(format)?;
        let key: &'static str = match half {
            TextureFormat::R16Float => "half_r",
            TextureFormat::Rg16Float => "half_rg",
            _ => "half_rgba",
        };
        if !self.proxy_pipelines.contains_key(key) {
            let module = self.device.create_shader_module(ShaderModuleDescriptor { label: None, source: ShaderSource::Wgsl(
                "@group(0) @binding(0) var src: texture_2d<f32>;
                 @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f { var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return vec4f(p[i], 0, 1); }
                 @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f { return textureLoad(src, vec2i(pos.xy), 0); }".into()) });
            let bgl = self
                .device
                .create_bind_group_layout(&BindGroupLayoutDescriptor {
                    label: None,
                    entries: &[BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::FRAGMENT,
                        count: None,
                        ty: BindingType::Texture {
                            sample_type: TextureSampleType::Float { filterable: false },
                            view_dimension: TextureViewDimension::D2,
                            multisampled: false,
                        },
                    }],
                });
            let layout = self
                .device
                .create_pipeline_layout(&PipelineLayoutDescriptor {
                    label: None,
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                });
            let targets = [Some(ColorTargetState {
                format: half,
                blend: None,
                write_mask: ColorWrites::ALL,
            })];
            let pl = self
                .device
                .create_render_pipeline(&RenderPipelineDescriptor {
                    label: Some("half proxy"),
                    layout: Some(&layout),
                    vertex: VertexState {
                        module: &module,
                        entry_point: Some("vs"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: MultisampleState::default(),
                    fragment: Some(FragmentState {
                        module: &module,
                        entry_point: Some("fs"),
                        compilation_options: Default::default(),
                        targets: &targets,
                    }),
                    multiview_mask: None,
                    cache: None,
                });
            self.proxy_pipelines.insert(key, pl);
        }
        let pl = self.proxy_pipelines[key].clone();
        let dev = self.device.clone();
        let t = self.tex_mut(id).unwrap();
        if t.proxy_half.is_none() {
            let ptex = dev.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: desc.w,
                    height: desc.h,
                    depth_or_array_layers: desc.d,
                },
                mip_level_count: desc.mips,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: half,
                usage: TextureUsages::TEXTURE_BINDING | TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let mut passes = Vec::new();
            for mip in 0..desc.mips {
                for layer in 0..desc.d {
                    let src = tex.create_view(&TextureViewDescriptor {
                        dimension: Some(TextureViewDimension::D2),
                        base_mip_level: mip,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        ..Default::default()
                    });
                    let dst = ptex.create_view(&TextureViewDescriptor {
                        base_mip_level: mip,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        dimension: Some(TextureViewDimension::D2),
                        ..Default::default()
                    });
                    let bg = dev.create_bind_group(&BindGroupDescriptor {
                        label: None,
                        layout: &pl.get_bind_group_layout(0),
                        entries: &[BindGroupEntry {
                            binding: 0,
                            resource: BindingResource::TextureView(&src),
                        }],
                    });
                    passes.push((dst, bg));
                }
            }
            t.proxy_half = Some(Box::new(Proxy {
                tex: ptex,
                format: half,
                dirty: true,
                passes,
            }));
        }
        let px = t.proxy_half.as_mut().unwrap();
        let out = (px.tex.clone(), px.format);
        if px.dirty {
            px.dirty = false;
            let passes: Vec<_> = px
                .passes
                .iter()
                .map(|(v, b)| (v.clone(), b.clone()))
                .collect();
            self.end_pass();
            let enc = self.encoder();
            for (dst, bg) in &passes {
                let mut p = enc.begin_render_pass(&RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: dst,
                        depth_slice: None,
                        resolve_target: None,
                        ops: Operations {
                            load: LoadOp::Clear(Color::BLACK),
                            store: StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                p.set_pipeline(&pl);
                p.set_bind_group(0, bg, &[]);
                p.draw(0..3, 0..1);
            }
            self.use_tex(id);
        }
        Some(out)
    }

    fn prepare_depth_proxies(&mut self, prog: &Program, stage: usize) {
        let stamp = (self.srv_epoch[stage], self.texture_epoch);
        let mut scans = prog.depth_scan.get();
        if scans[stage] == Some(stamp) {
            return;
        }
        let mut needs_scan = false;
        for b in prog
            .info
            .bindings
            .iter()
            .filter(|b| b.kind == Kind::Texture)
        {
            let id = *self.s.srv[stage]
                .get((b.binding as usize).wrapping_sub(32))
                .unwrap_or(&0);
            let Some(v) = self.view_obj(id) else { continue };
            if v.is_buf {
                continue;
            }
            let res = v.res;
            let Some(t) = self.tex(res) else { continue };
            let (tformat, tdesc) = (t.format, t.desc);
            let point = F32_HALF.load(Ordering::Relaxed)
                && b.sample == Sample::Float
                && b.binding < 128
                && (is_depth(tformat)
                    || (half_of(tformat).is_some()
                        && (tdesc.dim == TextureDimension::D3 || tdesc.samples > 1)));
            if point {
                needs_scan = true;
                let mut m = self.unfilt.get(&prog.uid).copied().unwrap_or((0, 0));
                if m.0 & (1 << b.binding) == 0 {
                    m.0 |= 1 << b.binding;
                    m.1 = samplers_paired_with(&prog.text, m.0);
                    self.unfilt.insert(prog.uid, m);
                    self.pdirty = true;
                    self.last_pl = None;
                }
            }
            if is_depth(tformat) && b.sample != Sample::Depth {
                needs_scan = true;
                self.depth_proxy(res, b.sample == Sample::Uint);
            } else if !is_depth(tformat) && b.sample == Sample::Depth {
                needs_scan = true;
                self.float_to_depth_proxy(res);
            } else if self.needs_half(tformat, b) {
                needs_scan = true;
                self.half_proxy(res);
            }
        }
        scans[stage] = (!needs_scan).then_some(stamp);
        prog.depth_scan.set(scans);
    }

    fn srv_view(&mut self, srv_id: u32, b: &Binding) -> Option<TextureView> {
        let (res, fmt, a, bb, c, d) = {
            let v = self.view_obj(srv_id)?;
            (v.res, v.fmt, v.a, v.b, v.c, v.d)
        };
        if self.astc_pending.contains(&res) {
            self.flush_astc();
        }
        let t = self.tex(res)?;
        let (tformat, desc, astc) = (t.format, t.desc, t.astc);
        let (a, bb) = if desc.skip == 0 || bb == 0xffff_ffff || bb == 0 {
            (a.saturating_sub(desc.skip), bb)
        } else {
            (
                a.saturating_sub(desc.skip),
                bb.saturating_sub(desc.skip.saturating_sub(a)).max(1),
            )
        };
        // Ordinary SRVs have an immutable cached view. Avoid cloning the
        // underlying texture handle on every cache hit; proxy refresh still
        // follows its original dirty-data and synchronization path.
        let needs_proxy = (is_depth(tformat) && b.sample != Sample::Depth)
            || (!is_depth(tformat) && b.sample == Sample::Depth)
            || (self.needs_half(tformat, b)
                && desc.dim != TextureDimension::D3
                && desc.samples == 1);
        if !needs_proxy {
            let key = srv_view_key(b.dim, false);
            if let Some(v) = self.view_obj(srv_id).and_then(|v| v.views.get(key)) {
                return Some(v.clone());
            }
        }
        let mut proxied = false;
        let (tex, format) = if is_depth(tformat) && b.sample != Sample::Depth {
            proxied = true;
            self.depth_proxy(res, b.sample == Sample::Uint)?
        } else if !is_depth(tformat) && b.sample == Sample::Depth {
            proxied = true;
            self.float_to_depth_proxy(res)?
        } else if self.needs_half(tformat, b)
            && desc.dim != TextureDimension::D3
            && desc.samples == 1
        {
            proxied = true;
            self.half_proxy(res)?
        } else {
            (self.tex(res)?.tex.clone(), tformat)
        };
        let key = srv_view_key(b.dim, proxied);
        if let Some(v) = self.view_obj(srv_id).and_then(|v| v.views.get(key)) {
            return Some(v.clone());
        }
        let total = desc.mips;
        let mip_count = if bb == 0xffff_ffff || bb == 0 {
            total.saturating_sub(a)
        } else {
            bb
        };
        let layers = desc.d;
        if matches!(
            b.dim,
            TextureViewDimension::Cube | TextureViewDimension::CubeArray
        ) && layers.saturating_sub(c) < 6
        {
            log_once(
                &format!("cubeview{res}"),
                &format!("cube SRV over a texture with {layers} layer(s): bound as an empty cube"),
            );
            return None;
        }
        let mut vd = TextureViewDescriptor {
            dimension: Some(b.dim),
            base_mip_level: a.min(total - 1),
            mip_level_count: Some(mip_count.min(total.saturating_sub(a)).max(1)),
            ..Default::default()
        };
        if matches!(
            b.dim,
            TextureViewDimension::D2Array
                | TextureViewDimension::Cube
                | TextureViewDimension::CubeArray
                | TextureViewDimension::D2
        ) {
            let cnt = match b.dim {
                TextureViewDimension::Cube => 6,
                TextureViewDimension::D2 => 1,
                _ => {
                    if d != 0 {
                        d
                    } else {
                        layers - c
                    }
                }
            };
            vd.base_array_layer = c.min(layers - 1);
            vd.array_layer_count = Some(cnt.min(layers.saturating_sub(c)).max(1));
        }
        if fmt != 0 && !is_depth(format) && !proxied {
            let mf = map_format(fmt, 0).format;
            if mf != format
                && mf.is_srgb() != format.is_srgb()
                && mf.remove_srgb_suffix() == format.remove_srgb_suffix()
            {
                vd.format = Some(mf);
            }
            if astc && mf.is_srgb() != format.is_srgb() {
                vd.format = Some(TextureFormat::Astc {
                    block: AstcBlock::B4x4,
                    channel: if mf.is_srgb() {
                        AstcChannel::UnormSrgb
                    } else {
                        AstcChannel::Unorm
                    },
                });
            }
        }
        if is_depth(format) && !proxied {
            vd.aspect = if fmt == 47 || fmt == 22 {
                TextureAspect::StencilOnly
            } else {
                TextureAspect::DepthOnly
            };
        }
        let v = self.scoped("SRV view", |_| tex.create_view(&vd))?;
        if !proxied {
            if let Some(vo) = self.view_obj_mut(srv_id) {
                vo.views.insert(key.to_string(), v.clone());
            }
        }
        Some(v)
    }

    fn uniform_alloc(&mut self, size: u64) -> (usize, u64) {
        let size = (size + 255) & !255;
        let slot = self.ubo_slot;
        let need_new = match self.ubo_slots[slot].get(self.ubo_chunk) {
            None => true,
            Some(_) => self.ubo_off + size + UBO_WINDOW > *UNIFORM_CHUNK_BYTES,
        };
        if need_new {
            if self.ubo_slots[slot].get(self.ubo_chunk).is_some() {
                self.ubo_chunk += 1;
                self.ubo_off = 0;
            }
            if self.ubo_slots[slot].get(self.ubo_chunk).is_none() {
                while self.ubo_shared.len() <= self.ubo_chunk {
                    let buf = self.device.create_buffer(&BufferDescriptor {
                        label: Some("uniform ring"),
                        size: *UNIFORM_CHUNK_BYTES * *UNIFORM_FRAME_SLOTS as u64,
                        // The browser's safe buffer-update path reuses this
                        // fenced ring to copy data in GPU command order.
                        usage: BufferUsages::UNIFORM
                            | BufferUsages::COPY_DST
                            | BufferUsages::COPY_SRC,
                        mapped_at_creation: false,
                    });
                    let id = self.uid();
                    self.ubo_shared.push((buf, id));
                }
                let (buf, id) = self.ubo_shared[self.ubo_chunk].clone();
                while self.ubo_slots[slot].len() <= self.ubo_chunk {
                    self.ubo_slots[slot].push(Chunk {
                        buf: buf.clone(),
                        id,
                        base: slot as u64 * *UNIFORM_CHUNK_BYTES,
                        stage: Vec::new(),
                        lo: u64::MAX,
                        hi: 0,
                    });
                }
            }
        }
        if *SHARED_CPU_STAGE && self.ubo_slots[slot][self.ubo_chunk].stage.capacity() == 0 {
            if let Some(spare) = self.ubo_cpu_spares.get_mut(self.ubo_chunk) {
                self.ubo_slots[slot][self.ubo_chunk].stage = std::mem::take(spare);
            }
        }
        let off = self.ubo_off;
        self.ubo_off += size;
        (self.ubo_chunk, off)
    }
    fn flush_uniforms(&mut self) -> Option<CommandBuffer> {
        let mut copies = None;
        // Only the active slot can have writes: present flushes before
        // rotating slots. Like the browser, skip untouched chunks.
        for c in &mut self.ubo_slots[self.ubo_slot] {
            if c.lo >= c.hi {
                continue;
            }
            let hi = ((c.hi + 3) & !3).min(c.stage.len() as u64);
            let data = &c.stage[c.lo as usize..hi as usize];
            if let (Some(belt), Some(size)) =
                (&mut self.uniform_belt, BufferSize::new(data.len() as u64))
            {
                let encoder = copies.get_or_insert_with(|| {
                    self.device
                        .create_command_encoder(&CommandEncoderDescriptor {
                            label: Some("uniform uploads"),
                        })
                });
                belt.write_buffer(encoder, &c.buf, c.base + c.lo, size)
                    .copy_from_slice(data);
            } else {
                self.queue.write_buffer(&c.buf, c.base + c.lo, data);
            }
            c.lo = u64::MAX;
            c.hi = 0;
        }
        copies.map(|encoder| {
            // Map only after this submission completes. Keep each frame slot fenced.
            self.uniform_belt
                .as_mut()
                .unwrap()
                .finish_and_recall_on_submit(&encoder);
            encoder.finish()
        })
    }

    /// Queue::write_buffer on a buffer referenced by the current encoder is
    /// executed *before* that encoder when it is submitted. The browser port
    /// preserves D3D11 NO_OVERWRITE semantics with a staged COPY_SRC and an
    /// ordered copy between draws; do the same for the native runtime.
    fn stage_ordered_buffer_upload(
        &mut self,
        destination: &Buffer,
        destination_offset: u64,
        data: &[u8],
    ) -> bool {
        let size = data.len() as u64;
        if !can_stage_ordered_buffer_upload(destination_offset, size)
            || size > *UNIFORM_CHUNK_BYTES - UBO_WINDOW
        {
            return false;
        }
        if size == 0 {
            return true;
        }
        let (ci, off) = self.uniform_alloc(size);
        let (source, source_offset) = {
            let chunk = &mut self.ubo_slots[self.ubo_slot][ci];
            let end = (off + size) as usize;
            if chunk.stage.len() < end {
                chunk.stage.resize(
                    end.max(262144)
                        .next_power_of_two()
                        .min(*UNIFORM_CHUNK_BYTES as usize),
                    0,
                );
            }
            chunk.stage[off as usize..end].copy_from_slice(data);
            chunk.lo = chunk.lo.min(off);
            chunk.hi = chunk.hi.max(off + size);
            (chunk.buf.clone(), chunk.base + off)
        };
        self.end_pass();
        self.encoder().copy_buffer_to_buffer(
            &source,
            source_offset,
            destination,
            destination_offset,
            size,
        );
        true
    }

    fn pack_copy(&mut self, prog: &Program, stage: usize) -> Option<(usize, u64)> {
        let pack = prog.pack.as_ref()?;
        if pack.size > UBO_WINDOW {
            log_once(
                &format!("packbig{}", prog.label),
                &format!(
                    "{}: constant buffers total {} bytes (> 64 KB)",
                    prog.label, pack.size
                ),
            );
            return None;
        }
        // Two draws sharing a shader and unchanged constant buffers produce
        // byte-identical data. The original path allocated and copied every
        // register for every draw even if the source never changed. Buffer
        // generations prevent stale reuse after a D3D resource ID is recycled;
        // versions and CB offsets track subsequent writes and subranges.
        let key = self.uniform_cache_on.then(|| UniformCacheKey {
            // Same layout and source stamps guarantee identical packed
            // bytes even across different shader programs and stages.
            program: if *SHARED_UNIFORM_LAYOUTS {
                pack.layout_id
            } else {
                prog.uid
            },
            stage: if *SHARED_UNIFORM_LAYOUTS {
                0
            } else {
                stage as u32
            },
            bindings: pack
                .members
                .iter()
                .map(|member| {
                    let cb = self.s.cb[stage]
                        .get(member.binding as usize)
                        .cloned()
                        .unwrap_or_default();
                    UniformBindingStamp {
                        buffer: cb.buf,
                        generation: self.obj_generation(cb.buf),
                        version: self.buf(cb.buf).map_or(0, |buffer| buffer.version),
                        first: cb.first,
                    }
                })
                .collect(),
        });
        if let Some(key) = &key {
            if let Some(&(ci, off)) = self.packed_uniform_cache.get(key) {
                if *PERF_DIAGNOSTICS {
                    self.perf.uniform_cache_hits += 1;
                    self.perf.uniform_bytes_saved += pack.size;
                }
                return Some((ci, off));
            }
        }
        if *PERF_DIAGNOSTICS && self.uniform_cache_on {
            self.perf.uniform_cache_misses += 1;
        }
        let (ci, off) = self.uniform_alloc(pack.size);
        let end = (off + pack.size) as usize;
        let mut stage_buf = {
            let chunk = &mut self.ubo_slots[self.ubo_slot][ci];
            if chunk.stage.len() < end {
                chunk.stage.resize(
                    (end.max(262144))
                        .next_power_of_two()
                        .min(*UNIFORM_CHUNK_BYTES as usize),
                    0,
                );
            }
            std::mem::take(&mut chunk.stage)
        };
        let block = &mut stage_buf[off as usize..end];
        // pack_uniforms constructs contiguous members, so only zero the
        // missing suffix of each member, rather than clearing the entire
        // allocation and immediately overwriting its populated bytes.
        for m in &pack.members {
            let (cb_buf, cb_first) = self.s.cb[stage]
                .get(m.binding as usize)
                .map(|c| (c.buf, c.first))
                .unwrap_or_default();
            let mut copied = 0;
            if let Some(Buf {
                shadow: Some(sh),
                size,
                ..
            }) = self.buf(cb_buf)
            {
                let from = cb_first as u64 * 16;
                let len = m.size.min(size.saturating_sub(from));
                if len > 0 {
                    block[m.offset as usize..(m.offset + len) as usize]
                        .copy_from_slice(&sh[from as usize..(from + len) as usize]);
                    copied = len;
                }
            }
            block[(m.offset + copied) as usize..(m.offset + m.size) as usize].fill(0);
        }
        let chunk = &mut self.ubo_slots[self.ubo_slot][ci];
        chunk.stage = stage_buf;
        chunk.lo = chunk.lo.min(off);
        chunk.hi = chunk.hi.max(end as u64);
        if let Some(key) = key {
            if self.packed_uniform_cache.len() >= 65536 {
                self.packed_uniform_cache.clear();
            }
            self.packed_uniform_cache.insert(key, (ci, off));
        }
        Some((ci, off))
    }

    fn white_texture(&mut self) -> TextureView {
        if let Some(v) = &self.white_view {
            return v.clone();
        }
        let tex = self.device.create_texture(&TextureDescriptor {
            label: Some("white"),
            size: Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: Origin3d::ZERO,
                aspect: TextureAspect::All,
            },
            &[255, 255, 255, 255],
            TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: None,
            },
            Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let v = tex.create_view(&TextureViewDescriptor::default());
        self.white_view = Some(v.clone());
        v
    }
    fn ramp_view(&mut self) -> Option<TextureView> {
        if let Some((id, v)) = &self.ramp_view {
            if *id == self.ramp_tex {
                return Some(v.clone());
            }
        }
        let t = self.tex(self.ramp_tex)?;
        if t.desc.w != 128 || t.desc.h != 1 {
            return None;
        }
        let v = t.tex.create_view(&TextureViewDescriptor {
            dimension: Some(TextureViewDimension::D2),
            ..Default::default()
        });
        self.ramp_view = Some((self.ramp_tex, v.clone()));
        Some(v)
    }
    fn dummy_texture(&mut self, b: &Binding) -> TextureView {
        let key = format!("{:?}|{:?}|{}", b.dim, b.sample, b.ms);
        if let Some(v) = self.dummy_tex.get(&key) {
            return v.clone();
        }
        let format = match b.sample {
            Sample::Uint => TextureFormat::Rgba8Uint,
            Sample::Sint => TextureFormat::Rgba8Sint,
            Sample::Depth => TextureFormat::Depth32Float,
            _ => TextureFormat::Rgba8Unorm,
        };
        let cube = matches!(
            b.dim,
            TextureViewDimension::Cube | TextureViewDimension::CubeArray
        );
        let dimension = match b.dim {
            TextureViewDimension::D3 => TextureDimension::D3,
            TextureViewDimension::D1 => TextureDimension::D1,
            _ => TextureDimension::D2,
        };
        let mut usage = TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST;
        if b.ms {
            usage |= TextureUsages::RENDER_ATTACHMENT;
            usage.remove(TextureUsages::COPY_DST);
        }
        let tex = self.device.create_texture(&TextureDescriptor {
            label: Some("dummy"),
            size: Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: if cube { 6 } else { 1 },
            },
            mip_level_count: 1,
            sample_count: if b.ms { 4 } else { 1 },
            dimension,
            format,
            usage,
            view_formats: &[],
        });
        let v = tex.create_view(&TextureViewDescriptor {
            dimension: Some(b.dim),
            ..Default::default()
        });
        self.dummy_tex.insert(key, v.clone());
        v
    }
    fn dummy_sampler(&mut self, cmp_: bool) -> Sampler {
        if cmp_ {
            self.dummy_cmp
                .get_or_insert_with(|| {
                    self.device.create_sampler(&SamplerDescriptor {
                        compare: Some(CompareFunction::Always),
                        ..Default::default()
                    })
                })
                .clone()
        } else {
            self.dummy_smp
                .get_or_insert_with(|| self.device.create_sampler(&SamplerDescriptor::default()))
                .clone()
        }
    }
    fn dummy_buffer(&mut self, binding: u32) -> Buffer {
        let dev = self.device.clone();
        self.dummy_bufs
            .entry(binding)
            .or_insert_with(|| {
                dev.create_buffer(&BufferDescriptor {
                    label: Some("dummy"),
                    size: 65536,
                    usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            })
            .clone()
    }
    fn counter_buffer(&mut self, buf_id: u32) -> Option<Buffer> {
        let dev = self.device.clone();
        let b = self.buf_mut(buf_id)?;
        Some(
            b.counter
                .get_or_insert_with(|| {
                    dev.create_buffer(&BufferDescriptor {
                        label: Some("uav counter"),
                        size: 16,
                        usage: BufferUsages::STORAGE
                            | BufferUsages::COPY_SRC
                            | BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    })
                })
                .clone(),
        )
    }

    fn local_bg_hit(
        &mut self,
        prog: &Program,
        stage: usize,
        group: u32,
        layout: u64,
    ) -> Option<BgResult> {
        let cache = prog.local_bg.borrow();
        let entry = cache[stage].as_ref()?;
        if entry.layout != layout
            || entry.group != group
            || entry.mask != self.unfilt.get(&prog.uid).copied().unwrap_or((0, 0))
        {
            return None;
        }
        let stamp = (
            self.object_epoch,
            self.srv_epoch[stage],
            self.sampler_epoch[stage],
        );
        let unchanged = *LOCAL_BG_EPOCHS && entry.validated.get() == stamp;
        for &(slot, id, generation, res, res_generation) in &entry.textures {
            if !unchanged {
                if self.s.srv[stage].get(slot).copied().unwrap_or(0) != id
                    || self.obj_generation(id) != generation
                {
                    return None;
                }
                if id == 0 {
                    if self.obj(0).is_some() {
                        return None;
                    }
                    continue;
                }
                if self.view_obj(id).is_none()
                    || self.obj_generation(res) != res_generation
                    || self.tex(res).is_none()
                {
                    return None;
                }
            }
            // Content writes can schedule clears or ASTC work without
            // changing identity; never skip these synchronization checks.
            if id != 0
                && (self.pending_clears.contains_key(&res) || self.astc_pending.contains(&res))
            {
                return None;
            }
        }
        if !unchanged {
            for &(slot, id, generation) in &entry.samplers {
                if self.s.smp[stage].get(slot).copied().unwrap_or(0) != id
                    || self.obj_generation(id) != generation
                {
                    return None;
                }
                if id == 0 {
                    if self.obj(0).is_some() {
                        return None;
                    }
                } else if !matches!(self.obj(id), Some(Obj::State(_))) {
                    return None;
                }
            }
            entry.validated.set(stamp);
        }
        // One hash lookup, not contains_key followed by get_mut. Keep the
        // owned handle while the dynamic constants are packed.
        let (bg, uid) = {
            let (bg, uid, frame) = self.bind_groups.get_mut(entry.key.as_slice())?;
            *frame = self.presents;
            (bg.clone(), *uid)
        };
        let dyn_off = if let Some(chunk_id) = entry.uniform_chunk {
            if !self.uniform_cache_on {
                return None;
            }
            let (ci, off) = self.pack_copy(prog, stage)?;
            let chunk = &self.ubo_slots[self.ubo_slot][ci];
            if chunk.id != chunk_id {
                return None;
            }
            Some((chunk.base + off) as u32)
        } else {
            None
        };
        let result = BgResult { bg, uid, dyn_off };
        for &(_, id, _, res, _) in &entry.textures {
            if id != 0 {
                self.use_tex(res);
            }
        }
        if *PERF_DIAGNOSTICS {
            self.perf.bind_hits += 1;
            self.perf.local_bind_hits += 1;
        }
        Some(result)
    }

    fn stage_bind_group(
        &mut self,
        stage: usize,
        prog: &Program,
        group: u32,
        bgl: &(BindGroupLayout, u64),
    ) -> Option<BgResult> {
        enum Res {
            Buf(Buffer, u64, Option<u64>),
            View(TextureView),
            Smp(Sampler),
        }
        let bindings = prog
            .group_bindings
            .get(&group)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let local_enabled = *LOCAL_BG_CACHE
            && stage < 2
            && !*PED_PROBE
            && !*TEXTURE_DIAGNOSTICS
            && !prog.label.starts_with("cascadeshadows_rendering");
        if local_enabled {
            if let Some(hit) = self.local_bg_hit(prog, stage, group, bgl.1) {
                return Some(hit);
            }
        }
        let mut local = local_enabled.then(|| LocalBg {
            layout: bgl.1,
            group,
            mask: self.unfilt.get(&prog.uid).copied().unwrap_or((0, 0)),
            key: smallvec::SmallVec::new(),
            uniform_chunk: None,
            textures: smallvec::SmallVec::new(),
            samplers: smallvec::SmallVec::new(),
            // First hit runs the full validation before setting the stamp.
            validated: std::cell::Cell::new((u64::MAX, u64::MAX, u64::MAX)),
        });
        // Most shaders use a handful of resources. Avoid allocating heap
        // vectors twice per draw before doing a bind-group cache lookup.
        // This changes only the temporary representation, not binding order
        // or the persistent cache key.
        let mut entries: smallvec::SmallVec<[(u32, Res); 8]> =
            smallvec::SmallVec::with_capacity(bindings.len());
        let mut key: smallvec::SmallVec<[u64; 40]> =
            smallvec::SmallVec::with_capacity(bindings.len() * 2 + 3);
        key.extend([bgl.1, prog.uid, stage as u64]);
        let mut dyn_off = None;
        let cloud_fix = stage == 1
            && prog.label.starts_with("cascadeshadows_rendering")
            && (prog.label.contains("CloudShadows") || prog.label.contains("CLOUDS"))
            && self.ramp_tex != 0
            && {
                let id = *self.s.srv[1].get(6).unwrap_or(&0);
                self.view_obj(id)
                    .filter(|v| !v.is_buf)
                    .and_then(|v| self.tex(v.res))
                    .map(|t| (t.desc.w, t.desc.h))
                    != Some((128, 1))
            };
        for b in bindings {
            match b.kind {
                Kind::Uniform => {
                    if b.binding == 15 {
                        match &prog.consts {
                            Some(c) => entries.push((15, Res::Buf(c.clone(), 0, None))),
                            None => {
                                log_once(
                                    &format!("c15{}", prog.label),
                                    &format!(
                                        "shader {} declares binding 15 but has no constant table",
                                        prog.label
                                    ),
                                );
                                return None;
                            }
                        }
                        continue;
                    }
                    let (ci, off) = self.pack_copy(prog, stage)?;
                    let c = &self.ubo_slots[self.ubo_slot][ci];
                    entries.push((
                        0,
                        Res::Buf(c.buf.clone(), 0, Some(prog.pack.as_ref().unwrap().size)),
                    ));
                    dyn_off = Some((c.base + off) as u32);
                    key.push(c.id);
                    if let Some(entry) = local.as_mut() {
                        entry.uniform_chunk = Some(c.id);
                    }
                }
                Kind::Sampler | Kind::SamplerCmp => {
                    let sid = *self.s.smp[stage]
                        .get((b.binding as usize).wrapping_sub(16))
                        .unwrap_or(&0);
                    let want_cmp = b.kind == Kind::SamplerCmp;
                    let st = self.state(sid);
                    if let Some(entry) = local.as_mut() {
                        if st.is_some() || (sid == 0 && self.obj(0).is_none()) {
                            entry.samplers.push((
                                (b.binding as usize).wrapping_sub(16),
                                sid,
                                self.obj_generation(sid),
                            ));
                        } else {
                            local = None;
                        }
                    }
                    let point = !want_cmp
                        && b.binding < 128
                        && self
                            .unfilt
                            .get(&prog.uid)
                            .is_some_and(|m| m.1 & (1 << b.binding) != 0);
                    let s = match st.as_ref().and_then(|s| {
                        s.sampler.clone().filter(|_| {
                            ((s.words.first().copied().unwrap_or(0) & 0x80) != 0) == want_cmp
                        })
                    }) {
                        Some(_) if point => {
                            key.push(sid as u64 | 1 << 40);
                            key.push(self.obj_generation(sid));
                            let dev_smp = self.nearest.get(&sid).cloned();
                            dev_smp.unwrap_or_else(|| {
                                let mut w = st.as_ref().unwrap().words.clone();
                                if let Some(f) = w.first_mut() {
                                    *f &= !0x7f;
                                }
                                let smp = self.make_sampler(&w);
                                self.nearest.insert(sid, smp.clone());
                                smp
                            })
                        }
                        Some(s) => {
                            key.push(sid as u64);
                            key.push(self.obj_generation(sid));
                            s
                        }
                        None => {
                            key.push(0);
                            self.dummy_sampler(want_cmp)
                        }
                    };
                    entries.push((b.binding, Res::Smp(s)));
                }
                Kind::Texture => {
                    if cloud_fix && b.binding == 38 {
                        if let Some(v) = self.ramp_view() {
                            let r = self.ramp_tex;
                            self.use_tex(r);
                            if let Some(t) = self.tex_mut(r) {
                                t.in_bg = true;
                            }
                            key.push(r as u64 | 1 << 41);
                            key.push(0);
                            entries.push((b.binding, Res::View(v)));
                            continue;
                        }
                    }
                    if cloud_fix && b.binding == 37 {
                        key.push(1 << 42);
                        key.push(0);
                        let d = self.white_texture();
                        entries.push((b.binding, Res::View(d)));
                        continue;
                    }
                    let id = *self.s.srv[stage]
                        .get((b.binding as usize).wrapping_sub(32))
                        .unwrap_or(&0);
                    let tex_res = self.view_obj(id).filter(|v| !v.is_buf).map(|v| v.res);
                    if let Some(r) = tex_res {
                        if self.pending_clears.contains_key(&r) {
                            self.materialize_clears(r);
                        }
                    }
                    let is_tex = tex_res.is_some();
                    let v = if is_tex { self.srv_view(id, b) } else { None };
                    if let Some(entry) = local.as_mut() {
                        if id == 0 && self.obj(0).is_none() {
                            entry.textures.push((
                                (b.binding as usize).wrapping_sub(32),
                                0,
                                self.obj_generation(0),
                                0,
                                0,
                            ));
                        } else if let Some(res) = tex_res.filter(|_| v.is_some()) {
                            if self.tex(res).is_some_and(|t| {
                                !is_depth(t.format)
                                    && b.sample != Sample::Depth
                                    && !self.needs_half(t.format, b)
                            }) {
                                entry.textures.push((
                                    (b.binding as usize).wrapping_sub(32),
                                    id,
                                    self.obj_generation(id),
                                    res,
                                    self.obj_generation(res),
                                ));
                            } else {
                                local = None;
                            }
                        } else {
                            local = None;
                        }
                    }
                    match v {
                        Some(v) => {
                            let res = tex_res.unwrap();
                            let view_gen = self.obj_generation(id);
                            let texture_gen = self.obj_generation(res);
                            self.use_tex(res);
                            if let Some(t) = self.tex_mut(res) {
                                t.in_bg = true;
                            }
                            key.push(id as u64);
                            key.push(view_gen);
                            key.push(texture_gen);
                            entries.push((b.binding, Res::View(v)));
                        }
                        None => {
                            if *TEXTURE_DIAGNOSTICS && stage == 1 && label_contains_ped(&prog.label)
                            {
                                let reason = if id == 0 {
                                    "SRV nao vinculado"
                                } else if self.view_obj(id).is_none() {
                                    "SRV inexistente"
                                } else if !is_tex {
                                    "SRV aponta para buffer"
                                } else {
                                    "textura com vista/formato incompativel"
                                };
                                log_once(
                                    &format!("ped-tex-{}-{}", prog.uid, b.binding),
                                    &format!(
                                        "ped missing texture: shader={} binding={} name={} srv={} reason={reason}",
                                        prog.label, b.binding, b.name, id
                                    ),
                                );
                            }
                            key.push(0);
                            let d = self.dummy_texture(b);
                            entries.push((b.binding, Res::View(d)));
                        }
                    }
                }
                Kind::ReadOnlyStorage | Kind::Storage => {
                    local = None;
                    let is_counter = b.binding >= 176;
                    let is_uav = b.binding >= 160;
                    let id = if is_uav {
                        *self.s.uav[stage]
                            .get((b.binding - if is_counter { 176 } else { 160 }) as usize)
                            .unwrap_or(&0)
                    } else {
                        *self.s.srv[stage]
                            .get((b.binding as usize).wrapping_sub(32))
                            .unwrap_or(&0)
                    };
                    let buf_id = self
                        .view_obj(id)
                        .filter(|v| v.is_buf)
                        .map(|v| (v.res, v.a, v.b));
                    let mut res_off = 0;
                    let mut res_size = None;
                    let gb = if is_counter {
                        match buf_id {
                            Some((r, _, _)) => self.counter_buffer(r),
                            None => None,
                        }
                        .unwrap_or_else(|| self.dummy_buffer(b.binding))
                    } else {
                        match buf_id.and_then(|(r, a, n)| {
                            self.buf(r).and_then(|bo| {
                                bo.gpu.clone().map(|g| (g, bo.stride, bo.bytes, a, n))
                            })
                        }) {
                            Some((g, stride, bytes, first, num)) => {
                                let stride = if stride == 0 { 4 } else { stride } as u64;
                                let off = first as u64 * stride;
                                if off != 0 && off % 256 == 0 {
                                    res_off = off;
                                    if num != 0 && num != 0xffff_ffff {
                                        res_size = Some((num as u64 * stride).min(bytes - off));
                                    }
                                } else if off != 0 {
                                    log_once(
                                        &format!("bufoff{}", prog.label),
                                        &format!(
                                            "{}: buffer view offset {off} is not 256-aligned; binding the whole buffer",
                                            prog.label
                                        ),
                                    );
                                }
                                g
                            }
                            None => self.dummy_buffer(b.binding),
                        }
                    };
                    if let Some((r, _, _)) = buf_id {
                        self.use_buf(r);
                        if let Some(bo) = self.buf_mut(r) {
                            bo.in_bg = true;
                        }
                        key.push(id as u64);
                        key.push(self.obj_generation(id));
                        key.push(self.obj_generation(r));
                    } else {
                        key.push(0);
                    }
                    key.push(res_off);
                    entries.push((b.binding, Res::Buf(gb, res_off, res_size)));
                }
                Kind::StorageTexture => {
                    local = None;
                    let uid = *self.s.uav[stage]
                        .get((b.binding as usize).wrapping_sub(160))
                        .unwrap_or(&0);
                    let (res, a, bb, c, vdim) = match self.view_obj(uid).filter(|v| !v.is_buf) {
                        Some(v) => (v.res, v.a, v.b, v.c, v.vdim),
                        None => {
                            log_once(
                                &format!("nouavtex{}", prog.label),
                                &format!(
                                    "{}: storage texture u{} has no UAV bound",
                                    prog.label,
                                    b.binding - 160
                                ),
                            );
                            return None;
                        }
                    };
                    if self.pending_clears.contains_key(&res) {
                        self.materialize_clears(res);
                    }
                    let (tex, tformat, layers) = {
                        let t = self.tex(res)?;
                        (t.tex.clone(), t.format, t.desc.d)
                    };
                    let k2 = format!("{:?}:{:?}", b.dim, tformat);
                    let v = match self.view_obj(uid).and_then(|v| v.views.get(&k2).cloned()) {
                        Some(v) => v,
                        None => {
                            let mut d = TextureViewDescriptor {
                                dimension: Some(b.dim),
                                base_mip_level: a,
                                mip_level_count: Some(1),
                                ..Default::default()
                            };
                            if b.dim == TextureViewDimension::D2Array {
                                d.base_array_layer = if vdim == 5 { bb } else { 0 };
                                d.array_layer_count = Some(if vdim == 5 { c } else { layers });
                            } else if b.dim == TextureViewDimension::D2 {
                                d.base_array_layer = if vdim == 5 { bb } else { 0 };
                                d.array_layer_count = Some(1);
                            }
                            let v = self.scoped("UAV view", |_| tex.create_view(&d))?;
                            self.view_obj_mut(uid).unwrap().views.insert(k2, v.clone());
                            v
                        }
                    };
                    self.use_tex(res);
                    self.mark_color_dirty(res);
                    if let Some(t) = self.tex_mut(res) {
                        t.in_bg = true;
                    }
                    key.push(uid as u64);
                    key.push(self.obj_generation(uid));
                    key.push(self.obj_generation(res));
                    entries.push((b.binding, Res::View(v)));
                }
            }
        }
        // JSON-based texture tracing is diagnostic only. Running it in a
        // normal session allocates buffers and grows a set every 600 frames.
        if *PED_PROBE
            && stage == 1
            && label_contains_ped(&prog.label)
            && !self.ped_probes.contains(&(prog.uid, self.presents / 600))
        {
            if self.ped_probes.len() > 256 {
                let oldest = (self.presents / 600).saturating_sub(1);
                self.ped_probes.retain(|(_, epoch)| *epoch >= oldest);
            }
            self.ped_probes.insert((prog.uid, self.presents / 600));
            let mut textures = Vec::new();
            for b in bindings {
                if b.kind == Kind::Texture {
                    let id = *self.s.srv[stage]
                        .get((b.binding as usize).wrapping_sub(32))
                        .unwrap_or(&0);
                    let view = self.view_obj(id);
                    let tex = view.and_then(|v| self.tex(v.res));
                    textures.push(serde_json::json!({
                        "binding": b.binding,
                        "name": b.name,
                        "srv": id,
                        "present": view.is_some(),
                        "buffer": view.map(|v| v.is_buf).unwrap_or(true),
                        "format": tex.map(|t| format!("{:?}", t.format)),
                        "size": tex.map(|t| [t.desc.w, t.desc.h, t.desc.d]),
                        "res": view.map(|v| v.res),
                        "mips": tex.map(|t| t.desc.mips),
                        "writes": tex.map(|t| t.writes),
                        "first": tex
                            .and_then(|t| t.first_bytes.as_ref())
                            .map(|b| b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
                    }));
                }
            }
            let constants: Vec<_> = self.s.cb[stage]
                .iter()
                .enumerate()
                .filter(|(_, c)| c.buf != 0)
                .map(|(slot, c)| {
                    let shadow = self.buf(c.buf).and_then(|b| b.shadow.as_ref());
                    let first = c.first as usize * 16;
                    let values: Vec<f32> = shadow
                        .and_then(|s| s.get(first..first.saturating_add(16)))
                        .map(|b| {
                            b.chunks_exact(4)
                                .map(|x| f32::from_le_bytes(x.try_into().unwrap()))
                                .collect()
                        })
                        .unwrap_or_default();
                    serde_json::json!({
                        "slot": slot,
                        "buffer": c.buf,
                        "first": c.first,
                        "first_vec4": values,
                    })
                })
                .collect();
            crate::bridge::emit(serde_json::json!({
                "type": "ped_probe",
                "program": prog.label,
                "textures": textures,
                "constants": constants,
            }));
        }
        if let Some((bg, uid, last_frame)) = self.bind_groups.get_mut(key.as_slice()) {
            *last_frame = self.presents;
            if *PERF_DIAGNOSTICS {
                self.perf.bind_hits += 1;
            }
            if let Some(mut entry) = local.take() {
                entry.key = key.clone();
                let mut slots = prog.local_bg.borrow_mut();
                if let Some(existing) = slots[stage].as_mut() {
                    **existing = entry;
                } else {
                    slots[stage] = Some(Box::new(entry));
                }
            }
            return Some(BgResult {
                bg: bg.clone(),
                uid: *uid,
                dyn_off,
            });
        }
        let wentries: smallvec::SmallVec<[BindGroupEntry; 8]> = entries
            .iter()
            .map(|(binding, r)| BindGroupEntry {
                binding: *binding,
                resource: match r {
                    Res::Buf(b, off, size) => BindingResource::Buffer(BufferBinding {
                        buffer: b,
                        offset: *off,
                        size: size.and_then(std::num::NonZeroU64::new),
                    }),
                    Res::View(v) => BindingResource::TextureView(v),
                    Res::Smp(s) => BindingResource::Sampler(s),
                },
            })
            .collect();
        let perf_start = (*PERF_DIAGNOSTICS).then(Instant::now);
        let bg = self.scoped_lazy(
            || format!("bind group {}", prog.label),
            |d| {
                d.create_bind_group(&BindGroupDescriptor {
                    label: None,
                    layout: &bgl.0,
                    entries: &wentries,
                })
            },
        )?;
        if let Some(perf_start) = perf_start {
            self.perf.bind_misses += 1;
            self.perf.bind_group_ms += perf_start.elapsed().as_secs_f64() * 1000.0;
        }
        if self.bind_groups.len() > BG_LIMIT * 3 / 2 {
            // Clearing everything makes the next frames recreate every group,
            // a measurable CPU spike. Keep the most recently used groups;
            // unique creation IDs break ties within a frame.
            let keep = BG_LIMIT / 2;
            let mut ages: Vec<(u64, u64)> = self
                .bind_groups
                .values()
                .map(|(_, uid, frame)| (*frame, *uid))
                .collect();
            let (_, cutoff, _) = ages.select_nth_unstable_by(keep, |a, b| b.cmp(a));
            let cutoff = *cutoff;
            let before = self.bind_groups.len();
            self.bind_groups
                .retain(|_, (_, uid, frame)| (*frame, *uid) >= cutoff);
            log(&format!(
                "bind group cache trimmed {} -> {}",
                before,
                self.bind_groups.len()
            ));
            self.perf.bind_trims += 1;
        }
        let uid = self.uid();
        if let Some(mut entry) = local {
            entry.key = key.clone();
            let mut slots = prog.local_bg.borrow_mut();
            if let Some(existing) = slots[stage].as_mut() {
                **existing = entry;
            } else {
                slots[stage] = Some(Box::new(entry));
            }
        }
        self.bind_groups
            .insert(key.into_vec(), (bg.clone(), uid, self.presents));
        Some(BgResult { bg, uid, dyn_off })
    }

    fn get_pipeline(
        &mut self,
        vs_id: u32,
        ps_id: u32,
        vs: &Rc<Program>,
        ps: Option<&Rc<Program>>,
        layout: &Rc<LayoutObj>,
    ) -> Option<Rc<Pl>> {
        let pi = self.pass_info.clone()?;
        let (topo, strip) = topology(self.s.topo);
        let strip_fmt = if strip && self.s.ib.0 != 0 {
            Some(if self.s.ib.1 == 57 {
                IndexFormat::Uint16
            } else {
                IndexFormat::Uint32
            })
        } else {
            None
        };
        // A draw's sixteen vertex-stream strides have a fixed upper bound.
        // Compute them on the stack instead of allocating a Vec per draw.
        let mut strides = [0u32; 16];
        for &(slot, _) in &layout.slots {
            let i = slot as usize;
            if i >= strides.len() {
                return None;
            }
            let v = &self.s.vb[i];
            if v.buf != 0 && self.buf(v.buf).map(|b| b.gpu.is_some()).unwrap_or(false) {
                strides[i] = v.stride;
            }
        }
        let mut st = PipeStates {
            sig: Vec::new(),
            rs: if self.s.rs != 0 {
                self.state(self.s.rs)
            } else {
                None
            },
            blend: if self.s.blend.0 != 0 {
                self.state(self.s.blend.0)
            } else {
                None
            },
            dss: if self.s.dss.0 != 0 {
                self.state(self.s.dss.0)
            } else {
                None
            },
        };
        let strip_code = match strip_fmt {
            Some(IndexFormat::Uint16) => 1,
            Some(_) => 2,
            None => 0,
        };
        let key = self.pipe_key(vs, ps, layout, &strides, self.s.topo, strip_code, &st, &pi);
        // The original browser waits on critical lighting jobs. Here the
        // render thread can wait on the native compiler's channel, but only
        // once per exact pipeline state and with a bounded timeout.
        let wait_critical =
            critical_lighting_pipeline(&vs.label, ps.map(|program| program.label.as_str()))
                && !matches!(self.pipelines.get(key.as_slice()), Some(PipeEntry::Done(_)))
                && self.lighting_waited.len() < 24
                && self.lighting_waited.insert(key.clone().into_vec());
        let wait_budget = if wait_critical {
            LIGHT_PIPELINE_WAIT
        } else {
            self.pipe_wait_left
        };
        if wait_critical {
            log_once(
                &format!("critical-pipeline-{}", vs.label),
                &format!(
                    "awaiting critical lighting pipeline up to {} ms: {} + {}",
                    wait_budget.as_millis(),
                    vs.label,
                    ps.map(|p| p.label.as_str()).unwrap_or("-")
                ),
            );
        }
        let _ = (vs_id, ps_id);
        match self.pipelines.get(key.as_slice()) {
            Some(PipeEntry::Done(p)) => return p.clone(),
            Some(PipeEntry::Pending) => {
                let start = Instant::now();
                let deadline = start + wait_budget;
                while !matches!(self.pipelines.get(key.as_slice()), Some(PipeEntry::Done(_))) {
                    let Ok((done, pipeline)) = self
                        .pipe_results
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    else {
                        break;
                    };
                    self.finish_pipeline(done, pipeline);
                }
                if !wait_critical {
                    self.pipe_wait_left = self.pipe_wait_left.saturating_sub(start.elapsed());
                }
                if let Some(PipeEntry::Done(p)) = self.pipelines.get(key.as_slice()) {
                    return p.clone();
                }
                self.pending_skips += 1;
                return None;
            }
            None => {}
        }
        self.pipe_creates += 1;
        st.sig = self.vs_sig()?;
        let Some((job, vb_req)) =
            self.create_pipeline(vs, ps, layout, &strides, topo, strip_fmt, &pi, &st)
        else {
            self.pipelines.insert(key.into_vec(), PipeEntry::Done(None));
            return None;
        };
        let recipe_id = self.record_recipe(vs, ps, layout, &strides, strip_code, &st, &pi);
        if let Some(tx) = self.pipe_jobs.clone() {
            let id = self.uid();
            self.pipe_pending.insert(
                id,
                (key.clone().into_vec(), vb_req, job.label.clone(), recipe_id),
            );
            self.pipelines
                .insert(key.clone().into_vec(), PipeEntry::Pending);
            let _ = tx.send((id, job));
            let start = Instant::now();
            let deadline = start + wait_budget;
            while let Ok((done, pipeline)) = self
                .pipe_results
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                self.finish_pipeline(done, pipeline);
                if done == id {
                    break;
                }
            }
            if !wait_critical {
                self.pipe_wait_left = self.pipe_wait_left.saturating_sub(start.elapsed());
            }
            if let Some(PipeEntry::Done(p)) = self.pipelines.get(key.as_slice()) {
                return p.clone();
            }
            self.pending_skips += 1;
            return None;
        }
        let pl = compile_pipeline(&self.device, &job, self.driver_pipeline_cache.as_ref()).map(
            |pipeline| {
                let uid = self.uid();
                Rc::new(Pl {
                    pipeline,
                    uid,
                    used: std::cell::Cell::new(false),
                    recipe_id,
                    vb_req,
                    label: job.label,
                })
            },
        );
        self.pipelines
            .insert(key.into_vec(), PipeEntry::Done(pl.clone()));
        pl
    }

    #[allow(clippy::too_many_arguments)]
    fn create_pipeline(
        &mut self,
        vs: &Rc<Program>,
        ps: Option<&Rc<Program>>,
        layout: &Rc<LayoutObj>,
        strides: &[u32],
        topo: PrimitiveTopology,
        strip_fmt: Option<IndexFormat>,
        pi: &PassInfo,
        st: &PipeStates,
    ) -> Option<(PipeJob, Vec<VbReq>)> {
        let vs_obj_sig = st.sig.clone();
        let label = format!(
            "{} + {}",
            vs.label,
            ps.map(|p| p.label.as_str()).unwrap_or("-")
        );
        let (bgl0, uid0) = if vs.info.bindings.iter().any(|b| b.group == 0) {
            self.bgl_for(vs, 0, 0)
        } else {
            self.empty_bgl()
        };
        let (bgl1, uid1) = match ps {
            Some(p) if p.info.bindings.iter().any(|b| b.group == 1) => self.bgl_for(p, 1, 1),
            _ => self.empty_bgl(),
        };
        let pl_layout = if let Some(layout) = self.pipeline_layouts.get(&(uid0, uid1)) {
            layout.clone()
        } else {
            let layout = self
                .device
                .create_pipeline_layout(&PipelineLayoutDescriptor {
                    label: None,
                    bind_group_layouts: &[Some(&bgl0), Some(&bgl1)],
                    immediate_size: 0,
                });
            self.pipeline_layouts.insert((uid0, uid1), layout.clone());
            layout
        };
        let remap = self.inter_stage_remap(vs, ps.map(|p| p.as_ref()));
        let vmod = self.vertex_module(
            vs,
            ps.map(|p| p.flat.as_slice()).unwrap_or(&[]),
            remap.as_ref(),
            vs.label == "im::VS_Blit"
                && ps
                    .map(|p| p.label == "im::PS_BlitDepthToAlpha")
                    .unwrap_or(false),
        )?;

        let mut by_slot: BTreeMap<u32, (Vec<VertexAttribute>, VertexStepMode)> = BTreeMap::new();
        for e in &layout.els {
            let Some(s) = vs_obj_sig.iter().find(|s| s.sem == e.sem && s.idx == e.idx) else {
                continue;
            };
            let Some(f) = vertex_format(e.fmt) else {
                log_once(
                    &format!("vf{}", e.fmt),
                    &format!("unsupported vertex format DXGI {}", e.fmt),
                );
                continue;
            };
            let ent = by_slot.entry(e.slot).or_insert_with(|| {
                (
                    Vec::new(),
                    if e.cls == 1 {
                        VertexStepMode::Instance
                    } else {
                        VertexStepMode::Vertex
                    },
                )
            });
            ent.0.push(VertexAttribute {
                format: f,
                offset: e.offset as u64,
                shader_location: s.reg,
            });
        }
        let max_slot = by_slot
            .keys()
            .next_back()
            .map(|s| *s as usize + 1)
            .unwrap_or(0);
        let mut vb_layouts: Vec<Option<(u64, VertexStepMode, Vec<VertexAttribute>)>> =
            vec![None; max_slot];
        let mut vb_req = Vec::new();
        for (slot, (attrs, step)) in &by_slot {
            let stride = strides[*slot as usize] as u64;
            vb_layouts[*slot as usize] = Some((stride, *step, attrs.clone()));
            let last = attrs
                .iter()
                .map(|a| a.offset + a.format.size())
                .max()
                .unwrap_or(0);
            vb_req.push(VbReq {
                slot: *slot,
                instance: *step == VertexStepMode::Instance,
                stride,
                last,
            });
        }

        let (rs, blend, dss) = (st.rs.clone(), st.blend.clone(), st.dss.clone());
        let mut primitive = PrimitiveState {
            topology: topo,
            strip_index_format: strip_fmt,
            ..Default::default()
        };
        match &rs {
            Some(r) => {
                let w = &r.words;
                primitive.cull_mode = match w.get(1) {
                    Some(2) => Some(Face::Front),
                    Some(3) => Some(Face::Back),
                    _ => None,
                };
                primitive.front_face = if w.get(2).copied().unwrap_or(0) != 0 {
                    FrontFace::Ccw
                } else {
                    FrontFace::Cw
                };
                if w.get(6).copied() == Some(0)
                    && self
                        .device
                        .features()
                        .contains(Features::DEPTH_CLIP_CONTROL)
                {
                    primitive.unclipped_depth = true;
                }
            }
            None => {
                primitive.cull_mode = Some(Face::Back);
                primitive.front_face = FrontFace::Cw;
            }
        }
        let depth_stencil = pi.ds_format.map(|fmt| {
            let mut d = DepthStencilState {
                format: fmt,
                depth_write_enabled: Some(false),
                depth_compare: Some(CompareFunction::Always),
                stencil: StencilState::default(),
                bias: DepthBiasState::default(),
            };
            if let Some(s) = &dss {
                let w = &s.words;
                let g = |i: usize| w.get(i).copied().unwrap_or(0);
                if g(0) != 0 {
                    d.depth_write_enabled = Some(g(1) == 1);
                    d.depth_compare = Some(cmp(g(2)).unwrap_or(CompareFunction::Less));
                }
                if has_stencil(fmt) && g(3) != 0 {
                    d.stencil.read_mask = g(4) & 0xff;
                    d.stencil.write_mask = (g(4) >> 8) & 0xff;
                    d.stencil.front = StencilFaceState {
                        fail_op: stencil_op(g(5)),
                        depth_fail_op: stencil_op(g(6)),
                        pass_op: stencil_op(g(7)),
                        compare: cmp(g(8)).unwrap_or(CompareFunction::Always),
                    };
                    d.stencil.back = StencilFaceState {
                        fail_op: stencil_op(g(9)),
                        depth_fail_op: stencil_op(g(10)),
                        pass_op: stencil_op(g(11)),
                        compare: cmp(g(12)).unwrap_or(CompareFunction::Always),
                    };
                }
            }
            if pi.ro_depth {
                d.depth_write_enabled = Some(false);
            }
            if pi.ro_stencil {
                d.stencil.write_mask = 0;
            }
            if let Some(r) = &rs {
                d.bias = DepthBiasState {
                    constant: r.words.get(3).copied().unwrap_or(0) as i32,
                    slope_scale: wf(r.words.get(5).copied().unwrap_or(0)),
                    clamp: wf(r.words.get(4).copied().unwrap_or(0)),
                };
            }
            // Controlled parity experiment: determine whether an incorrect
            // stencil mask is discarding the GTA's deferred lighting over
            // characters. Never enabled in normal gameplay.
            if std::env::var("MUGUET_DIAG_LIGHTING_STENCIL").as_deref() == Ok("off")
                && (label.contains("deferred_lighting") || label.contains("tiled_lighting"))
            {
                d.stencil.front.compare = CompareFunction::Always;
                d.stencil.back.compare = CompareFunction::Always;
                d.stencil.write_mask = 0;
                log_once(
                    "lighting-stencil-bypass",
                    "DIAGNOSTIC: deferred lighting stencil test bypassed for A/B",
                );
            }
            d
        });
        let a2c = blend
            .as_ref()
            .map(|b| b.words.first().copied().unwrap_or(0) != 0)
            .unwrap_or(false)
            && pi.samples <= 1
            && ps.map(|p| p.info.outputs.contains(&0)).unwrap_or(false);
        let mut targets: Vec<Option<ColorTargetState>> = Vec::new();
        let fmod = match ps {
            Some(p) => {
                for (i, f) in pi.rt_formats.iter().enumerate() {
                    let Some(format) = f else {
                        targets.push(None);
                        continue;
                    };
                    if !p.info.outputs.contains(&(i as u32)) {
                        targets.push(Some(ColorTargetState {
                            format: *format,
                            blend: None,
                            write_mask: ColorWrites::empty(),
                        }));
                        continue;
                    }
                    let (bl, write) = blend_for(blend.as_deref(), i);

                    let blendable = self
                        .adapter
                        .get_texture_format_features(*format)
                        .flags
                        .contains(TextureFormatFeatureFlags::BLENDABLE);
                    targets.push(Some(ColorTargetState {
                        format: *format,
                        blend: if blendable { bl } else { None },
                        write_mask: write,
                    }));
                }
                let missing: Vec<_> = p
                    .info
                    .outputs
                    .iter()
                    .filter(|&&l| pi.rt_formats.get(l as usize).copied().flatten().is_none())
                    .collect();
                if !missing.is_empty() {
                    log_once(
                        &format!("psout{}", p.label),
                        &format!(
                            "{} writes colour output(s) {:?} with no render target bound",
                            p.label, missing
                        ),
                    );
                }
                Some(self.pixel_module(p, a2c, remap.as_ref(), &vs.clip_locs)?)
            }
            None if !vs.clip_locs.is_empty() => {
                for format in &pi.rt_formats {
                    targets.push(format.map(|format| ColorTargetState {
                        format,
                        blend: None,
                        write_mask: ColorWrites::empty(),
                    }));
                }
                let mapped: Vec<_> = vs
                    .clip_locs
                    .iter()
                    .map(|loc| {
                        remap
                            .as_ref()
                            .and_then(|r| r.0.get(loc).copied())
                            .unwrap_or(*loc)
                    })
                    .collect();
                let code = clip_fragment("", &mapped)?;
                Some(self.variant(vs, &format!("clip-only-{mapped:?}"), |_| code)?)
            }
            None => None,
        };
        let multisample = MultisampleState {
            count: pi.samples.max(1),
            mask: !0,
            alpha_to_coverage_enabled: pi.samples > 1
                && blend
                    .as_ref()
                    .map(|b| b.words.first().copied().unwrap_or(0) != 0)
                    .unwrap_or(false),
        };
        Some((
            PipeJob {
                label,
                layout: pl_layout,
                vmod,
                fmod,
                vbs: vb_layouts,
                primitive,
                depth_stencil,
                multisample,
                targets,
            },
            vb_req,
        ))
    }

    fn collect_pipelines(&mut self) {
        // Most frames have no compiling pipelines. Avoid locking/polling the
        // receiver thousands of times per frame after warmup is complete.
        // Every compiler submission registers itself in pipe_pending first.
        if self.pipe_pending.is_empty() {
            return;
        }
        while let Ok((id, pipeline)) = self.pipe_results.try_recv() {
            self.finish_pipeline(id, pipeline);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pipe_key(
        &self,
        vs: &Program,
        ps: Option<&Rc<Program>>,
        layout: &LayoutObj,
        strides: &[u32],
        topo: u32,
        strip_code: i64,
        st: &PipeStates,
        pi: &PassInfo,
    ) -> smallvec::SmallVec<[i64; 48]> {
        let mut key = smallvec::SmallVec::<[i64; 48]>::new();
        key.extend([
            vs.stable as i64,
            ps.map(|p| p.stable as i64).unwrap_or(0),
            layout.stable as i64,
        ]);
        for uid in std::iter::once(vs.uid).chain(ps.map(|p| p.uid)) {
            if let Some(m) = self.unfilt.get(&uid) {
                key.extend([-9, m.0 as i64, (m.0 >> 64) as i64]);
            }
        }
        for &(slot, _) in &layout.slots {
            key.push(strides[slot as usize] as i64);
        }
        let sid = |s: &Option<Rc<StateObj>>| s.as_ref().map(|s| s.stable as i64).unwrap_or(0);
        key.extend([
            topo as i64,
            strip_code,
            sid(&st.blend),
            sid(&st.dss),
            sid(&st.rs),
        ]);
        key.extend_from_slice(&pi.pipeline_suffix);
        key
    }

    #[allow(clippy::too_many_arguments)]
    fn record_recipe(
        &mut self,
        vs: &Program,
        ps: Option<&Rc<Program>>,
        layout: &LayoutObj,
        strides: &[u32],
        strip_code: i64,
        st: &PipeStates,
        pi: &PassInfo,
    ) -> Option<u64> {
        if !*PIPE_CACHE || vs.hash.is_empty() || ps.is_some_and(|p| p.hash.is_empty()) {
            return None;
        }
        let mask = |uid: u64| {
            self.unfilt
                .get(&uid)
                .map(|m| [m.0.to_string(), m.1.to_string()])
        };
        let words = |s: &Option<Rc<StateObj>>| s.as_ref().map(|s| s.words.clone());
        let r = serde_json::json!({
            "vs": vs.hash, "ps": ps.map(|p| p.hash.clone()),
            "sig": st.sig.iter().map(|e| [e.sem, e.idx, e.reg]).collect::<Vec<_>>(),
            "els": layout.els.iter().map(|e| [e.sem, e.idx, e.fmt, e.slot, e.offset, e.cls]).collect::<Vec<_>>(),
            "slots": layout.slots, "strides": strides, "topo": self.s.topo, "strip": strip_code,
            "rs": words(&st.rs), "blend": words(&st.blend), "dss": words(&st.dss),
            "rt": pi.rt_formats.iter().map(|f| f.map(|f| format!("{f:?}"))).collect::<Vec<_>>(),
            "ds": pi.ds_format.map(|f| format!("{f:?}")), "samples": pi.samples, "rod": pi.ro_depth, "ros": pi.ro_stencil,
            "uv": mask(vs.uid), "up": ps.and_then(|p| mask(p.uid)),
        });
        let line = format!("{r}\n");
        let id = stable_hash(&line.trim_end());
        if self.recipe_ids.contains(&id) {
            return Some(id);
        }
        if self.recipe_bytes > RECIPE_LIMIT {
            return None;
        }
        self.recipe_ids.insert(id);
        self.recipe_bytes += line.len() as u64;
        self.recipe_batch.push_str(&line);
        if self.recipe_batch.len() >= 64 << 10 {
            self.flush_recipe_batch();
        }
        Some(id)
    }

    fn flush_recipe_batch(&mut self) {
        if self.recipe_batch.is_empty() {
            return;
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.recipe_path())
        {
            if f.write_all(self.recipe_batch.as_bytes()).is_ok() {
                self.recipe_batch.clear();
            }
        }
    }

    fn recipe_path(&self) -> PathBuf {
        self.shader_dir
            .parent()
            .unwrap_or(&self.shader_dir)
            .join("pipelines-v1.jsonl")
    }

    fn hot_recipe_path(&self) -> PathBuf {
        self.recipe_path().with_file_name("pipelines-hot-v1.json")
    }

    fn save_hot_recipes(&mut self) {
        let mut used: Vec<u64> = self
            .pipelines
            .values()
            .filter_map(|entry| match entry {
                PipeEntry::Done(Some(pl)) if pl.used.get() => pl.recipe_id,
                _ => None,
            })
            .collect();
        let current = used.len();
        if current == 0 {
            return;
        }
        let mut seen = HashSet::new();
        used.extend_from_slice(&self.hot_recipe_ids);
        used.retain(|id| seen.insert(*id));
        used.truncate(8192);
        if let Ok(bytes) = serde_json::to_vec(&used) {
            // This file is a disposable performance hint, never a source of
            // compiled code or authority. A truncated file falls back to full warmup.
            if std::fs::write(self.hot_recipe_path(), bytes).is_ok() {
                self.hot_recipe_ids = used;
            }
        }
        log(&format!(
            "pipeline working set: total={} used={} hot_history={}",
            self.pipelines.len(),
            current,
            self.hot_recipe_ids.len()
        ));
    }

    fn schedule_warm_recipe(&mut self, id: u64, recipe: Box<str>) {
        if *SHADER_AWARE_WARMUP {
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&recipe) else {
                return;
            };
            if let Some(hash) = missing_recipe_shader(&parsed, &self.warm_seen) {
                self.warm_waiting
                    .entry(hash.to_owned())
                    .or_default()
                    .push((id, recipe));
                return;
            }
        }
        self.warm.push_back((id, recipe));
    }

    fn load_recipes(&mut self) {
        if !*PIPE_CACHE {
            return;
        }
        use std::io::{BufRead, Read};
        let Ok(file) = std::fs::File::open(self.recipe_path()) else {
            return;
        };
        self.recipe_bytes = file.metadata().map_or(0, |m| m.len());
        // The catalog is a disposable optimization hint. Refuse a damaged
        // or unexpectedly huge catalog rather than allocate unbounded RAM.
        if self.recipe_bytes > RECIPE_LIMIT + (1 << 20) {
            log("pipeline recipe catalog exceeds budget; compiling on demand");
            return;
        }
        self.hot_recipe_ids = std::fs::read(self.hot_recipe_path())
            .ok()
            .filter(|b| b.len() <= 256 << 10)
            .and_then(|bytes| serde_json::from_slice::<Vec<u64>>(&bytes).ok())
            .unwrap_or_default();
        self.hot_recipe_ids.truncate(8192);
        let hot: HashSet<u64> = self.hot_recipe_ids.iter().copied().collect();
        let policy = std::env::var("WGR_HOT_PIPELINES").unwrap_or_default();
        let selective = policy == "1" && hot.len() >= 128;
        let priority = policy == "priority" && hot.len() >= 128;
        let mut cold = Vec::new();
        let mut reader =
            std::io::BufReader::with_capacity(64 << 10, file.take(RECIPE_LIMIT + (1 << 20)));
        let mut line = String::new();
        let mut queued_bytes = 0usize;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let record = recipe_record(&line);
            let id = stable_hash(&record);
            if !self.recipe_ids.insert(id) {
                continue;
            }
            if selective && !hot.contains(&id) {
                continue;
            }
            // Queue only the compact JSON text; parsing thousands of arrays
            // and maps up front expands the catalog several times in RAM.
            // The same record is decoded once, immediately before warm_one.
            if record.len() <= 256 << 10 && !record.is_empty() {
                queued_bytes += record.len();
                if priority && !hot.contains(&id) {
                    cold.push((id, Box::<str>::from(record)));
                } else {
                    self.schedule_warm_recipe(id, record.into());
                }
            }
        }
        for (id, record) in cold {
            self.schedule_warm_recipe(id, record);
        }
        log(&format!(
            "pipeline recipe policy: selective={selective} indexed={} selected={}",
            self.recipe_ids.len(),
            self.warm.len()
        ));
        log(&format!(
            "pipeline cache: {} recipes to build during loading",
            self.warm.len()
        ));
        log(&format!(
            "pipeline recipe queue: {} bytes of compact records",
            queued_bytes
        ));
        if *SHADER_AWARE_WARMUP {
            log(&format!(
                "shader-aware warmup: {} recipes waiting for shader declarations",
                self.warm_waiting.values().map(Vec::len).sum::<usize>()
            ));
        }
        self.warm_t0 = Some(Instant::now());
    }

    fn warm_step(&mut self, budget: Duration) {
        // Bound speculative precompilation, never the on-demand pipeline path.
        // Default remains the historical unbounded warmup for A/B comparison.
        static LIMIT: LazyLock<u64> = LazyLock::new(|| {
            std::env::var("WGR_WARM_PIPELINE_LIMIT")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&v| v >= 128)
                .unwrap_or(u64::MAX)
        });
        if self.warmed >= *LIMIT {
            self.warm.clear();
            self.warm_waiting.clear();
        }
        let start = Instant::now();
        while start.elapsed() < budget && self.pipe_pending.len() < 8 && self.warmed < *LIMIT {
            let Some((id, r)) = self.warm.pop_front() else {
                break;
            };
            let Ok(recipe) = serde_json::from_str::<serde_json::Value>(&r) else {
                continue;
            };
            if self.warm_one(&recipe, id).is_some() {
                self.warmed += 1;
            }
        }
        if self.warm.is_empty() {
            if let Some(t0) = self.warm_t0.take() {
                log(&format!(
                    "pipeline cache: built {} pipelines in {:.1} s",
                    self.warmed,
                    t0.elapsed().as_secs_f64()
                ));
            }
        }
    }

    fn warm_one(&mut self, r: &serde_json::Value, recipe_id: u64) -> Option<()> {
        let u = |v: &serde_json::Value| v.as_u64().map(|x| x as u32);
        let arr = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
        let words = |v: &serde_json::Value| {
            v.as_array()
                .map(|a| {
                    Rc::new(StateObj {
                        words: a
                            .iter()
                            .filter_map(|x| x.as_u64().map(|x| x as u32))
                            .collect::<Vec<_>>(),
                        sampler: None,
                        stable: 0,
                    })
                })
                .map(|mut s| {
                    Rc::get_mut(&mut s).unwrap().stable = stable_hash(&s.words);
                    s
                })
        };
        let vs = self.warm_program(r["vs"].as_str()?, 0)?;
        let ps = match r["ps"].as_str() {
            Some(h) => Some(self.warm_program(h, 1)?),
            None => None,
        };
        for (p, m) in std::iter::once((&vs, &r["uv"])).chain(ps.iter().map(|p| (p, &r["up"]))) {
            if let Some(m) = m.as_array() {
                let a: u128 = m.first()?.as_str()?.parse().ok()?;
                let b: u128 = m.get(1)?.as_str()?.parse().ok()?;
                self.unfilt.insert(p.uid, (a, b));
            }
        }
        let els: Vec<El> = arr(&r["els"])
            .iter()
            .filter_map(|e| {
                let e = e.as_array()?;
                let g = |i: usize| e.get(i).and_then(u);
                Some(El {
                    sem: g(0)?,
                    idx: g(1)?,
                    fmt: g(2)?,
                    slot: g(3)?,
                    offset: g(4)?,
                    cls: g(5)?,
                })
            })
            .collect();
        let slots: Vec<(u32, u32)> = arr(&r["slots"])
            .iter()
            .filter_map(|s| {
                let s = s.as_array()?;
                Some((u(s.first()?)?, u(s.get(1)?)?))
            })
            .collect();
        let layout = Rc::new(LayoutObj {
            stable: layout_stable(&els, &slots),
            els,
            slots,
        });
        let strides: Vec<u32> = arr(&r["strides"]).iter().filter_map(u).collect();
        if strides.len() != 16 {
            return None;
        }
        let st = PipeStates {
            sig: arr(&r["sig"])
                .iter()
                .filter_map(|e| {
                    let e = e.as_array()?;
                    Some(SigEl {
                        sem: u(e.first()?)?,
                        idx: u(e.get(1)?)?,
                        reg: u(e.get(2)?)?,
                    })
                })
                .collect(),
            rs: words(&r["rs"]),
            blend: words(&r["blend"]),
            dss: words(&r["dss"]),
        };
        let fmt = |v: &serde_json::Value| -> Option<Option<TextureFormat>> {
            match v.as_str() {
                None => Some(None),
                Some(n) => parse_format(n).map(Some),
            }
        };
        let rt_formats = arr(&r["rt"]).iter().map(fmt).collect::<Option<Vec<_>>>()?;
        let pi = PassInfo::new(
            rt_formats.into(),
            u(&r["samples"])?,
            fmt(&r["ds"])?,
            r["rod"].as_bool()?,
            r["ros"].as_bool()?,
            1,
            1,
        );
        let topo_raw = u(&r["topo"])?;
        let (topo, _) = topology(topo_raw);
        let strip_code = r["strip"].as_i64()?;
        let strip_fmt = match strip_code {
            1 => Some(IndexFormat::Uint16),
            2 => Some(IndexFormat::Uint32),
            _ => None,
        };
        let key = self.pipe_key(
            &vs,
            ps.as_ref(),
            &layout,
            &strides,
            topo_raw,
            strip_code,
            &st,
            &pi,
        );
        if self.pipelines.contains_key(key.as_slice()) {
            return None;
        }
        let (job, vb_req) = self.create_pipeline(
            &vs,
            ps.as_ref(),
            &layout,
            &strides,
            topo,
            strip_fmt,
            &pi,
            &st,
        )?;
        let tx = self.pipe_jobs.clone()?;
        let id = self.uid();
        self.pipe_pending.insert(
            id,
            (
                key.clone().into_vec(),
                vb_req,
                job.label.clone(),
                Some(recipe_id),
            ),
        );
        self.pipelines.insert(key.into_vec(), PipeEntry::Pending);
        let _ = tx.send((id, job));
        Some(())
    }

    fn warm_program(&mut self, hash: &str, stage: u32) -> Option<Rc<Program>> {
        if let Some(p) = self.warm_programs.get(hash) {
            return Some(p.clone());
        }
        if !shader_retry_ready(self.shader_failures.get(hash), Instant::now()) {
            return None;
        }
        let p = self.load_program(hash, stage);
        if let Some(program) = &p {
            self.shader_failures.remove(hash);
            self.warm_programs.insert(hash.to_string(), program.clone());
        } else {
            self.shader_failures
                .insert(hash.to_string(), Instant::now());
        }
        p
    }

    fn finish_pipeline(&mut self, id: u64, pipeline: Option<RenderPipeline>) {
        let Some((key, vb_req, label, recipe_id)) = self.pipe_pending.remove(&id) else {
            return;
        };
        let entry = pipeline.map(|pipeline| {
            let uid = self.uid();
            Rc::new(Pl {
                pipeline,
                uid,
                used: std::cell::Cell::new(false),
                recipe_id,
                vb_req,
                label,
            })
        });
        self.pipelines.insert(key, PipeEntry::Done(entry));
        // A completed job replaces only its Pending entry. last_pl can only
        // contain a successful, immutable pipeline; a pending draw leaves it
        // None and already retries on the next draw. Do not invalidate the
        // active pipeline on every unrelated speculative completion.
    }

    fn vs_sig(&self) -> Option<Vec<SigEl>> {
        match self.obj(self.s.shader[0]) {
            Some(Obj::Shader(s)) => Some(s.sig.clone()),
            _ => None,
        }
    }

    #[track_caller]
    fn skip(&mut self) {
        self.skipped += 1;
        // Cold shader/pipeline compilation can skip a draw inside an occlusion
        // query. Such a query cannot prove that the model is hidden: sending
        // back zero would incorrectly cull its geometry for later frames.
        if let Some(active) = self.occlusion_active {
            if let Some(Obj::Query(query)) = self.obj_mut(active) {
                query.skipped_draw = true;
            }
        }
        if *SKIPPED_DRAW_TRACE {
            let origin = std::panic::Location::caller();
            let labels = [self.s.shader[0], self.s.shader[1]]
                .map(|id| match self.obj(id) {
                    Some(Obj::Shader(shader)) => {
                        let name = self
                            .shader_index
                            .get(&shader.hash)
                            .map(|s| {
                                format!(
                                    "{}::{}",
                                    s["effect"].as_str().unwrap_or("?"),
                                    s["program"].as_str().unwrap_or("?")
                                )
                            })
                            .unwrap_or_else(|| shader.hash.clone());
                        format!("{id}:{name}")
                    }
                    _ => format!("{id}:unbound"),
                })
                .join(" + ");
            log_once(
                &format!("skip-draw-{}-{}", origin.line(), labels),
                &format!(
                    "draw skipped at {}:{} shaders=[{}] rt0={} ds={}",
                    origin.file(),
                    origin.line(),
                    labels,
                    self.s.rt[0].tex,
                    self.s.ds.tex
                ),
            );
        }
    }

    fn do_draw(&mut self, p: u64) {
        if self.dbg_idx != 0 {
            let lim = atomic(&self.mem, self.dbg_idx).load(Ordering::Relaxed);
            if lim >= 0 {}
        }
        let mb = self.base;
        let u = move |w: u64| unsafe {
            std::ptr::read_volatile(mb.add(((p + w) * 4) as usize) as *const u32)
        };
        let (kind, count, inst, start, base_vertex, start_instance) =
            (u(0), u(1), u(2), u(3), u(4) as i32, u(5));
        self.collect_pipelines();
        if *UNIFORM_CACHE_AB {
            let enabled = (self.uniform_ab_epoch.elapsed().as_secs() / 20).is_multiple_of(2);
            if enabled != self.uniform_cache_on {
                self.uniform_cache_on = enabled;
                log(&format!("perf A/B: uniform_cache={enabled}"));
            }
        }
        let vs_id = self.s.shader[0];
        let ps_id = self.s.shader[1];
        let Some(vs) = self.shader_program(vs_id) else {
            if *TEXTURE_DIAGNOSTICS {
                log_once(
                    &format!("missing-vs-{vs_id}"),
                    &format!("draw skipped: VS {vs_id} not available"),
                );
            }
            self.skip();
            return;
        };
        let ps = if ps_id != 0 {
            match self.shader_program(ps_id) {
                Some(p) => Some(p),
                None => {
                    if *TEXTURE_DIAGNOSTICS {
                        log_once(
                            &format!("missing-ps-{ps_id}"),
                            &format!("draw skipped: PS {ps_id} not available (VS {})", vs.label),
                        );
                    }
                    self.skip();
                    return;
                }
            }
        } else {
            None
        };
        if let Some(p) = &ps {
            if p.label.ends_with("::PS_SmoothStep") && self.s.rt[0].tex != 0 {
                self.ramp_tex = self.s.rt[0].tex;
            }
        }
        if !*CLOUD_SHADOWS
            && ps.as_ref().is_some_and(|p| {
                p.label.starts_with("cascadeshadows_rendering") && p.label.contains("CloudShadows")
            })
        {
            self.skip();
            return;
        }
        // Pause-map fog tiles use world coordinates and the original depth
        // program. Keep their programs separate from the normalized HUD mask.
        let pause = vs.label == "im::VS_Blit"
            && ps
                .as_ref()
                .map(|p| p.label == "im::PS_BlitDepthToAlpha")
                .unwrap_or(false)
            && self
                .state(self.s.blend.0)
                .map(|b| {
                    b.words.get(2) == Some(&1)
                        && b.words.get(5) == Some(&4)
                        && b.words.get(9) == Some(&8)
                })
                .unwrap_or(false);
        let (vs, ps) = if pause {
            let Some(hash) = self
                .shader_index
                .iter()
                .find(|(_, r)| {
                    r.get("effect").and_then(|v| v.as_str()) == Some("im")
                        && r.get("program").and_then(|v| v.as_str()) == Some("VS_TransformUnlit_IM")
                })
                .map(|(h, _)| h.clone())
            else {
                self.skip();
                return;
            };
            let ps_hash = match self.obj(ps_id) {
                Some(Obj::Shader(s)) => s.hash.clone(),
                _ => {
                    self.skip();
                    return;
                }
            };
            let mut programs = Vec::new();
            for (hash, stage) in [(hash, 0), (ps_hash, 1)] {
                let key = format!("pause:{hash}");
                let program = match self.map_programs.get(&key) {
                    Some(p) => p.clone(),
                    None => {
                        let Some(p) = self.load_map_program(&hash, stage, true) else {
                            self.skip();
                            return;
                        };
                        self.map_programs.insert(key, p.clone());
                        p
                    }
                };
                programs.push(program);
            }
            (programs[0].clone(), Some(programs[1].clone()))
        } else {
            (vs, ps)
        };
        let layout = match self.obj(self.s.layout) {
            Some(Obj::Layout(l)) => l.clone(),
            None if self.s.layout == 0 && vs.procedural_vertices => {
                // A null layout is not a missing resource when the vertex
                // shader declares only builtins. This restores postfx draws
                // such as BokehSprites rather than silently discarding them.
                log_once(
                    "procedural-null-layout",
                    "rendering procedural vertices with a null input layout",
                );
                self.empty_vertex_layout.clone()
            }
            _ => {
                self.skip();
                return;
            }
        };
        let ped_label = ps
            .as_ref()
            .filter(|p| *TEXTURE_DIAGNOSTICS && label_contains_ped(&p.label));
        if *LIGHTING_TRACE {
            if let Some(light) = ps.as_ref().filter(|p| {
                p.label.starts_with("deferred_lighting")
                    || p.label.starts_with("tiled_lighting")
                    || p.label.contains("PS_Composite")
            }) {
                log_once(
                    &format!("lighting-trace-{}", light.uid),
                    &format!(
                        "lighting trace: VS={} PS={} ds={} dss={} rt0={} textures={} shader_bindings={}",
                        vs.label,
                        light.label,
                        self.s.ds.tex,
                        self.s.dss.0,
                        self.s.rt[0].tex,
                        self.s.srv[1].iter().take(12).map(u32::to_string).collect::<Vec<_>>().join(","),
                        light.info.bindings.len()
                    ),
                );
            }
        }
        if *TEXTURE_DIAGNOSTICS {
            if let Some(ped) = ped_label {
                log_once(
                    &format!("ped-draw-{}", ped.uid),
                    &format!(
                        "ped draw reached pipeline: VS={} PS={} fragments={} bindings={}",
                        vs.label,
                        ped.label,
                        ped.info.outputs.len(),
                        ped.info.bindings.len()
                    ),
                );
            }
        }
        self.prepare_depth_proxies(&vs, 0);
        if let Some(p) = &ps {
            self.prepare_depth_proxies(p, 1);
        }
        if !self.ensure_pass() {
            self.skip();
            return;
        }
        if let (true, Some(ped), Some(pi)) =
            (*TEXTURE_DIAGNOSTICS, ped_label, self.pass_info.as_ref())
        {
            let blend = self.state(self.s.blend.0);
            let targets = pi
                .rt_formats
                .iter()
                .enumerate()
                .map(|(slot, format)| {
                    let (_, mask) = blend_for(blend.as_deref(), slot);
                    format!("RT{slot}:{format:?}/write={:04b}", mask.bits())
                })
                .collect::<Vec<_>>()
                .join(", ");
            log_once(
                &format!("ped-targets-{}", ped.uid),
                &format!("ped render targets: {} [{}]", ped.label, targets),
            );
        }
        let pl = if !self.pdirty && self.last_pl.is_some() {
            self.last_pl.clone()
        } else {
            let pl = self.get_pipeline(vs_id, ps_id, &vs, ps.as_ref(), &layout);
            self.last_pl = pl.clone();
            self.pdirty = false;
            pl
        };
        let Some(pl) = pl else {
            if *TEXTURE_DIAGNOSTICS {
                if let Some(ped) = ped_label {
                    log_once(
                        &format!("ped-no-pipeline-{}", ped.uid),
                        &format!(
                            "ped draw skipped: pipeline unavailable for {} (VS {})",
                            ped.label, vs.label
                        ),
                    );
                }
            }
            self.skip();
            return;
        };

        let g0 = if vs.group_bindings.contains_key(&0) {
            let bgl = self.bgl_for(&vs, 0, 0);
            match self.stage_bind_group(0, &vs, 0, &bgl) {
                Some(g) => Some(g),
                None => {
                    self.skip();
                    return;
                }
            }
        } else {
            None
        };
        let g1 = match &ps {
            Some(p) if p.group_bindings.contains_key(&1) => {
                let bgl = self.bgl_for(p, 1, 1);
                match self.stage_bind_group(1, p, 1, &bgl) {
                    Some(g) => Some(g),
                    None => {
                        self.skip();
                        return;
                    }
                }
            }
            _ => None,
        };

        if self.pass.is_none() && !self.ensure_pass() {
            self.skip();
            return;
        }

        let indexed = kind == 4 || (kind < 4 && (kind & 1) != 0);
        // Without vertex streams there is no offset to fold the builtins
        // into. Pass the original draw offsets to WebGPU for these shaders.
        let (fold_v, fold_i) = (
            vs.vid && !layout.slots.is_empty(),
            vs.iid && !layout.slots.is_empty(),
        );
        let v_first = if indexed || fold_v { 0 } else { start };
        let i_first = if fold_i { 0 } else { start_instance };

        // Binding a handful of vertex streams should not allocate a Vec on
        // every draw; SmallVec spills only for unusually large layouts.
        let mut vb_binds: smallvec::SmallVec<[(u32, Buffer, u64, u64); 8]> =
            smallvec::SmallVec::new();
        for &(slot, cls) in &layout.slots {
            let vb = self.s.vb[slot as usize];
            match self
                .buf(vb.buf)
                .and_then(|b| b.gpu.clone().map(|g| (g, b.bytes)))
            {
                None => {
                    let dev = self.device.clone();
                    let z = self
                        .zero_vb
                        .get_or_insert_with(|| {
                            dev.create_buffer(&BufferDescriptor {
                                label: Some("zero vb"),
                                size: ZERO_VB_SIZE,
                                usage: BufferUsages::VERTEX,
                                mapped_at_creation: false,
                            })
                        })
                        .clone();
                    self.vb_avail[slot as usize] = ZERO_VB_SIZE;
                    vb_binds.push((slot, z, 0, u64::MAX));
                }
                Some((g, bytes)) => {
                    let shift: i64 = if cls == 1 {
                        if fold_i {
                            start_instance as i64 * vb.stride as i64
                        } else {
                            0
                        }
                    } else if fold_v {
                        (if indexed {
                            base_vertex as i64
                        } else {
                            start as i64
                        }) * vb.stride as i64
                    } else {
                        0
                    };
                    let voff = (vb.offset as i64 + shift).max(0) as u64;
                    self.vb_avail[slot as usize] = bytes.saturating_sub(voff);
                    vb_binds.push((slot, g, voff, vb.buf as u64));
                    self.use_buf(vb.buf);
                }
            }
        }
        let mut ib_max = u64::MAX;
        let mut ib_bind = None;
        if indexed && kind < 4 {
            let (ibid, ifmt, ioff) = self.s.ib;
            let Some((g, bytes)) = self
                .buf(ibid)
                .and_then(|b| b.gpu.clone().map(|g| (g, b.bytes)))
            else {
                self.skip();
                return;
            };
            let fmt = if ifmt == 57 {
                IndexFormat::Uint16
            } else {
                IndexFormat::Uint32
            };
            let isz = if fmt == IndexFormat::Uint16 { 2 } else { 4 };
            ib_max = (bytes.saturating_sub(ioff as u64) / isz).saturating_sub(start as u64);
            ib_bind = Some((g, fmt, ioff as u64, ibid));
            self.use_buf(ibid);
        } else if kind == 4 {
            let (ibid, ifmt, ioff) = self.s.ib;
            if let Some(g) = self.buf(ibid).and_then(|b| b.gpu.clone()) {
                ib_bind = Some((
                    g,
                    if ifmt == 57 {
                        IndexFormat::Uint16
                    } else {
                        IndexFormat::Uint32
                    },
                    ioff as u64,
                    ibid,
                ));
                self.use_buf(ibid);
            }
        }
        // Avoid cloning PassInfo's attachment Vec for every draw when only
        // the two dimensions are needed for a scissor rectangle.
        let (pass_width, pass_height) = self
            .pass_info
            .as_ref()
            .map(|pi| (pi.width, pi.height))
            .unwrap();
        let rs_scissor = self.s.rs != 0
            && self
                .state(self.s.rs)
                .map(|r| r.words.get(7).copied().unwrap_or(0) != 0)
                .unwrap_or(false);
        let scissor = if rs_scissor && !self.s.scissors.is_empty() {
            let c = self.s.scissors[0];
            let x0 = pass_width.min(c[0]);
            let y0 = pass_height.min(c[1]);
            let x1 = pass_width.min(x0.max(c[2]));
            let y1 = pass_height.min(y0.max(c[3]));
            [x0, y0, x1 - x0, y1 - y0]
        } else {
            [0, 0, pass_width, pass_height]
        };
        let viewport = self.s.viewports.first().copied();
        let bf = self.s.blend.1;
        let sref = self.s.dss.1;

        let (mut d_count, mut d_inst) = (count as i64, inst as i64);
        if kind < 4 {
            for r in &pl.vb_req {
                let avail = self.vb_avail[r.slot as usize];
                let n: i64 = if avail < r.last {
                    0
                } else if r.stride != 0 {
                    ((avail - r.last) / r.stride + 1) as i64
                } else {
                    i64::MAX
                };
                if r.instance {
                    d_inst = d_inst.min(n - i_first as i64);
                } else if !indexed {
                    d_count = d_count.min(n - v_first as i64);
                }
            }
            if indexed {
                d_count = d_count.min(ib_max as i64);
            }
            if d_count != count as i64 || d_inst != inst as i64 {
                log_once(
                    &format!("clamp{}", pl.label),
                    &format!(
                        "draw clamped to its buffers ({}): {count} x {inst} -> {d_count} x {d_inst}",
                        pl.label
                    ),
                );
                if d_count <= 0 || d_inst <= 0 {
                    self.skip();
                    return;
                }
            }
        }
        let args = if kind >= 4 {
            match self.buf(u(1)).and_then(|b| b.gpu.clone()) {
                Some(g) => {
                    self.use_buf(u(1));
                    Some((g, u(2) as u64))
                }
                None => {
                    self.skip();
                    return;
                }
            }
        } else {
            None
        };

        let st = &mut self.pass_st;
        let pass = self.pass.as_mut().unwrap();
        if st.pl != Some(pl.uid) {
            pass.set_pipeline(&pl.pipeline);
            st.pl = Some(pl.uid);
        }
        for (i, g) in [g0, g1].into_iter().enumerate() {
            if let Some(g) = g {
                let d = g.dyn_off.unwrap_or(u32::MAX);
                if st.bg[i] != Some((g.uid, d)) {
                    match g.dyn_off {
                        Some(o) => pass.set_bind_group(i as u32, &g.bg, &[o]),
                        None => pass.set_bind_group(i as u32, &g.bg, &[]),
                    }
                    st.bg[i] = Some((g.uid, d));
                }
            }
        }
        for (slot, g, off, ident) in &vb_binds {
            let key = (*ident, *off);
            if st.vb[*slot as usize] != Some(key) {
                pass.set_vertex_buffer(*slot, g.slice(*off..));
                st.vb[*slot as usize] = Some(key);
            }
        }
        if let Some((g, fmt, off, ident)) = &ib_bind {
            if st.ib != Some((*ident as u64, *fmt, *off)) {
                pass.set_index_buffer(g.slice(*off..), *fmt);
                st.ib = Some((*ident as u64, *fmt, *off));
            }
        }
        if let Some(v) = viewport {
            if st.vp != Some(v) {
                pass.set_viewport(
                    v[0],
                    v[1],
                    v[2].max(1.0),
                    v[3].max(1.0),
                    v[4].clamp(0.0, 1.0),
                    v[5].clamp(v[4].clamp(0.0, 1.0), 1.0),
                );
                st.vp = Some(v);
            }
        }
        if st.sc != Some(scissor) {
            pass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
            st.sc = Some(scissor);
        }
        if st.bf != Some(bf) {
            pass.set_blend_constant(Color {
                r: bf[0],
                g: bf[1],
                b: bf[2],
                a: bf[3],
            });
            st.bf = Some(bf);
        }
        if st.sref != Some(sref) {
            pass.set_stencil_reference(sref);
            st.sref = Some(sref);
        }
        match kind {
            4 => {
                let (g, off) = args.unwrap();
                pass.draw_indexed_indirect(&g, off);
            }
            5.. => {
                let (g, off) = args.unwrap();
                pass.draw_indirect(&g, off);
            }
            _ => {
                if indexed {
                    pass.draw_indexed(
                        start..start + d_count as u32,
                        if fold_v { 0 } else { base_vertex },
                        i_first..i_first + d_inst as u32,
                    );
                } else {
                    pass.draw(
                        v_first..v_first + d_count as u32,
                        i_first..i_first + d_inst as u32,
                    );
                }
            }
        }
        pl.used.set(true);
        self.draws += 1;
        // One-shot, opt-in G-buffer readback after a real ped draw. Unlike a
        // screenshot of the final swapchain, this reveals whether the
        // deferred material's RT0 contains the debug albedo before lighting.
        let gbuffer_dump = PED_GBUFFER_PATH.as_ref();
        if self.presents >= *PED_GBUFFER_DUMP_AFTER_PRESENTS
            && crate::bridge::world_ready()
            && ps
                .as_ref()
                .is_some_and(|shader| shader.label.contains("PS_DeferredPedTextured"))
            && gbuffer_dump.is_some()
            && !PED_GBUFFER_DUMPED.swap(true, Ordering::SeqCst)
        {
            let path = gbuffer_dump.unwrap().clone();
            for slot in 0..4 {
                let rt = self.s.rt[slot].clone();
                if rt.tex == 0 {
                    continue;
                }
                let output = if slot == 0 {
                    path.clone()
                } else {
                    let mut next = path.clone();
                    next.set_file_name(format!("ped-rt{slot}.bgra"));
                    next
                };
                self.dump_ped_gbuffer(rt.tex, rt.mip, rt.slice, &output);
            }
        }
    }

    fn dump_ped_gbuffer(&mut self, id: u32, mip: u32, layer: u32, path: &Path) {
        let Some((texture, format, desc)) = self.tex(id).map(|t| (t.tex.clone(), t.format, t.desc))
        else {
            log("G-buffer diagnostic: missing RT0 texture");
            return;
        };
        if !matches!(
            format,
            TextureFormat::Bgra8Unorm | TextureFormat::Rgba8Unorm
        ) || desc.dim != TextureDimension::D2
            || desc.samples != 1
        {
            log(&format!("G-buffer diagnostic: unsupported RT0 {format:?}"));
            return;
        }
        let (w, h) = ((desc.w >> mip).max(1), (desc.h >> mip).max(1));
        if w > 4096 || h > 4096 {
            log("G-buffer diagnostic: dimensions exceed limit");
            return;
        }
        let row_bytes = w * 4;
        let aligned_row = row_bytes.div_ceil(256) * 256;
        let staging = self.device.create_buffer(&BufferDescriptor {
            label: Some("one-shot ped G-buffer diagnostic"),
            size: aligned_row as u64 * h as u64,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.end_pass();
        self.encoder().copy_texture_to_buffer(
            TexelCopyTextureInfo {
                texture: &texture,
                mip_level: mip,
                origin: Origin3d {
                    x: 0,
                    y: 0,
                    z: layer,
                },
                aspect: TextureAspect::All,
            },
            TexelCopyBufferInfo {
                buffer: &staging,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(aligned_row),
                    rows_per_image: Some(h),
                },
            },
            Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.flush();
        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(MapMode::Read, move |result| {
            let _ = tx.send(result.is_ok());
        });
        let _ = self.device.poll(PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(8)),
        });
        if rx.recv_timeout(Duration::from_secs(8)) != Ok(true) {
            log("G-buffer diagnostic: mapping failed or timed out");
            return;
        }
        let mapped = match staging.slice(..).get_mapped_range() {
            Ok(mapped) => mapped,
            Err(error) => {
                log(&format!(
                    "G-buffer diagnostic: mapped range unavailable: {error}"
                ));
                staging.unmap();
                return;
            }
        };
        let mut packed = Vec::with_capacity(row_bytes as usize * h as usize);
        for y in 0..h as usize {
            let from = y * aligned_row as usize;
            packed.extend_from_slice(&mapped[from..from + row_bytes as usize]);
        }
        drop(mapped);
        staging.unmap();
        if let Err(error) = std::fs::write(path, packed) {
            log(&format!("G-buffer diagnostic: cannot save RT0: {error}"));
            return;
        }
        let metadata = serde_json::json!({
            "kind": "wgr-ped-gbuffer-rt0-v1",
            "width": w, "height": h,
            "format": format!("{format:?}"),
            "bytes_per_pixel": 4,
            "path": path.display().to_string(),
            "note": "RT0 after one ped draw; read before deferred lighting. Not the final screen."
        });
        let _ = std::fs::write(path.with_extension("json"), metadata.to_string());
        log(&format!(
            "G-buffer diagnostic: saved RT0 {w}x{h} {format:?} to {}",
            path.display()
        ));
    }

    fn do_dispatch(&mut self, x: u32, y: u32, z: u32) {
        let cs_id = self.s.shader[2];
        let Some(prog) = self.shader_program(cs_id) else {
            self.skipped += 1;
            return;
        };
        if *LIGHTING_TRACE && (prog.label.contains("lighting") || prog.label.contains("Luminance"))
        {
            log_once(
                &format!("compute-light-trace-{}", prog.uid),
                &format!(
                    "compute lighting trace: program={} dispatch={}x{}x{} bindings={}",
                    prog.label,
                    x,
                    y,
                    z,
                    prog.info.bindings.len()
                ),
            );
        }
        self.prepare_depth_proxies(&prog, 2);
        self.end_pass();

        let mut subs = Vec::new();
        for b in prog.group_bindings.get(&0).cloned().unwrap_or_default() {
            if b.kind != Kind::StorageTexture {
                continue;
            }
            let uid = *self.s.uav[2]
                .get((b.binding as usize).wrapping_sub(160))
                .unwrap_or(&0);
            let tf = self
                .view_obj(uid)
                .filter(|v| !v.is_buf)
                .and_then(|v| self.tex(v.res))
                .map(|t| t.format);
            if let (Some(tf), Some(bf)) = (tf, b.format) {
                if tf != bf {
                    if let Some(name) = wgsl_format_name(tf) {
                        subs.push((b.binding, b.format_name.clone(), name.to_string()));
                    }
                }
            }
        }
        let cmask = self.unfilt.get(&prog.uid).copied().unwrap_or((0, 0));
        let key = format!(
            "{}|{}|{:x}",
            prog.uid,
            subs.iter()
                .map(|s| format!("{}:{}", s.0, s.2))
                .collect::<Vec<_>>()
                .join(";"),
            cmask.0
        );
        if !self.compute.contains_key(&key) {
            let cprog = if subs.is_empty() {
                prog.clone()
            } else {
                let mut text = prog.text.clone();
                for (binding, from, to) in &subs {
                    let re = Regex::new(&format!(
                        r"(@binding\({binding}u?\)\s*var\s+\w+\s*:\s*texture_storage_\w+<){}",
                        regex::escape(from)
                    ))
                    .unwrap();
                    text = re
                        .replace(&text, format!("${{1}}{to}").as_str())
                        .into_owned();
                }
                let label = format!("{} [uav formats]", prog.label);
                match self.scoped("compute variant", |d| {
                    d.create_shader_module(ShaderModuleDescriptor {
                        label: Some(&label),
                        source: ShaderSource::Wgsl(text.as_str().into()),
                    })
                }) {
                    Some(module) => {
                        let info = parse_wgsl(&text);
                        let mut gb: BTreeMap<u32, Vec<Binding>> = BTreeMap::new();
                        for b in &info.bindings {
                            gb.entry(b.group).or_default().push(b.clone());
                        }
                        for v in gb.values_mut() {
                            v.sort_by_key(|b| b.binding);
                        }
                        let uid = self.uid();
                        Rc::new(Program {
                            module,
                            info,
                            consts: prog.consts.clone(),
                            pack: prog.pack.as_ref().map(|p| Pack {
                                members: p
                                    .members
                                    .iter()
                                    .map(|m| PackMember {
                                        binding: m.binding,
                                        size: m.size,
                                        offset: m.offset,
                                    })
                                    .collect(),
                                size: p.size,
                                layout_id: p.layout_id,
                            }),
                            text,
                            flat: vec![],
                            group_bindings: gb,
                            depth_scan: std::cell::Cell::new([None; 3]),
                            local_bg: RefCell::new(std::array::from_fn(|_| None)),
                            variants: RefCell::new(HashMap::new()),
                            label: prog.label.clone(),
                            uid,
                            stable: uid | 1 << 63,
                            hash: String::new(),
                            vid: false,
                            iid: false,
                            procedural_vertices: false,
                            out_locs: vec![],
                            in_locs: vec![],
                            clip: false,
                            clip_locs: Vec::new(),
                        })
                    }
                    None => {
                        self.compute.insert(key.clone(), None);
                        self.skipped += 1;
                        return;
                    }
                }
            };
            let entries: Vec<_> = cprog
                .info
                .bindings
                .iter()
                .filter(|b| b.group == 0)
                .map(|b| Self::layout_entry_masked(b, 2, cmask))
                .collect();
            let bgl = self
                .device
                .create_bind_group_layout(&BindGroupLayoutDescriptor {
                    label: None,
                    entries: &entries,
                });
            let layout = self
                .device
                .create_pipeline_layout(&PipelineLayoutDescriptor {
                    label: None,
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                });
            let label = cprog.label.clone();
            let pl = self.scoped(&format!("compute pipeline {label}"), |d| {
                d.create_compute_pipeline(&ComputePipelineDescriptor {
                    label: Some(&label),
                    layout: Some(&layout),
                    module: &cprog.module,
                    entry_point: Some("main"),
                    compilation_options: Default::default(),
                    cache: None,
                })
            });
            let uid = self.uid();
            self.compute
                .insert(key.clone(), pl.map(|p| (p, bgl, uid, cprog)));
        }
        let Some((pl, bgl, bgl_uid, cprog)) = self.compute.get(&key).cloned().flatten() else {
            self.skipped += 1;
            return;
        };
        let Some(g0) = self.stage_bind_group(2, &cprog, 0, &(bgl, bgl_uid)) else {
            self.skipped += 1;
            return;
        };
        let enc = self.encoder();
        let mut cp = enc.begin_compute_pass(&ComputePassDescriptor::default());
        cp.set_pipeline(&pl);
        match g0.dyn_off {
            Some(o) => cp.set_bind_group(0, &g0.bg, &[o]),
            None => cp.set_bind_group(0, &g0.bg, &[]),
        }
        cp.dispatch_workgroups(x, y, z);
    }

    fn clear_view(&mut self, id: u32, mip: u32, slice: u32) -> Option<TextureView> {
        let t = self.tex(id)?;
        if t.desc.dim == TextureDimension::D3 {
            return Some(t.tex.create_view(&TextureViewDescriptor {
                base_mip_level: mip,
                mip_level_count: Some(1),
                base_array_layer: slice,
                array_layer_count: Some(1),
                dimension: Some(TextureViewDimension::D2),
                ..Default::default()
            }));
        }
        self.target_view(id, 0, mip, slice).map(|v| v.0)
    }

    fn in_open_pass(&self, id: u32) -> bool {
        self.pass.is_some()
            && self
                .pass_key
                .as_ref()
                .map(|k| (0..9).any(|i| k[i * 4] == id))
                .unwrap_or(false)
    }
    fn clear_rt(&mut self, id: u32, mip: u32, slice: u32, c: [f32; 4]) {
        if let Some(t) = self.tex(id) {
            if t.desc.w <= 8 && t.desc.h <= 8 {
                log_once(
                    &format!("clearsmall{}x{}{c:?}", t.desc.w, t.desc.h),
                    &format!("clear small texture {}x{} color={c:?}", t.desc.w, t.desc.h),
                );
            }
        }
        let Some(three) = self.tex(id).map(|t| t.desc.dim == TextureDimension::D3) else {
            return;
        };
        self.mark_color_dirty(id);
        if *EAGER_CLEARS {
            self.materialize_clears(id);
            self.clear_rt_now(
                id,
                mip,
                slice,
                Color {
                    r: f64::from(c[0]),
                    g: f64::from(c[1]),
                    b: f64::from(c[2]),
                    a: f64::from(c[3]),
                },
            );
            return;
        }
        if three {
            self.materialize_clears(id);
            self.clear_rt_now(
                id,
                mip,
                slice,
                Color {
                    r: c[0] as f64,
                    g: c[1] as f64,
                    b: c[2] as f64,
                    a: c[3] as f64,
                },
            );
            return;
        }
        if self.in_open_pass(id) {
            self.end_pass();
        }
        let list = self.pending_clears.entry(id).or_default();
        let color = Color {
            r: c[0] as f64,
            g: c[1] as f64,
            b: c[2] as f64,
            a: c[3] as f64,
        };
        match list.iter_mut().find(|e| e.0 == mip && e.1 == slice) {
            Some(e) => e.2.color = Some(color),
            None => list.push((
                mip,
                slice,
                PendingClear {
                    color: Some(color),
                    ..Default::default()
                },
            )),
        }
    }
    fn clear_ds(&mut self, id: u32, mip: u32, slice: u32, flags: u32, depth: f32, stencil: u32) {
        let Some((fmt, three)) = self
            .tex(id)
            .map(|t| (t.format, t.desc.dim == TextureDimension::D3))
        else {
            return;
        };
        self.mark_depth_dirty(id);
        let d = (flags & 1 != 0).then(|| depth.clamp(0.0, 1.0));
        let st = (flags & 2 != 0 && has_stencil(fmt)).then_some(stencil);
        if d.is_none() && st.is_none() {
            return;
        }
        if *EAGER_CLEARS {
            self.materialize_clears(id);
            self.clear_ds_now(id, mip, slice, d, st);
            return;
        }
        if three {
            self.materialize_clears(id);
            self.clear_ds_now(id, mip, slice, d, st);
            return;
        }
        if self.in_open_pass(id) {
            self.end_pass();
        }
        let list = self.pending_clears.entry(id).or_default();
        match list.iter_mut().find(|e| e.0 == mip && e.1 == slice) {
            Some(e) => {
                if d.is_some() {
                    e.2.depth = d;
                }
                if st.is_some() {
                    e.2.stencil = st;
                }
            }
            None => list.push((
                mip,
                slice,
                PendingClear {
                    depth: d,
                    stencil: st,
                    ..Default::default()
                },
            )),
        }
    }

    fn materialize_clears(&mut self, id: u32) {
        let Some(list) = self.pending_clears.remove(&id) else {
            return;
        };
        self.end_pass();
        for (mip, slice, c) in list {
            if let Some(color) = c.color {
                self.clear_rt_now(id, mip, slice, color);
            }
            if c.depth.is_some() || c.stencil.is_some() {
                self.clear_ds_now(id, mip, slice, c.depth, c.stencil);
            }
        }
    }
    fn clear_rt_now(&mut self, id: u32, mip: u32, slice: u32, color: Color) {
        if self.tex(id).is_none() {
            return;
        }
        self.end_pass();
        let Some(view) = self.clear_view(id, mip, slice) else {
            return;
        };
        self.use_tex(id);
        self.encoder().begin_render_pass(&RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(color),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let Some(t) = self.tex_mut(id) {
            t.writes = t.writes.saturating_add(1);
        }
    }
    fn clear_ds_now(
        &mut self,
        id: u32,
        mip: u32,
        slice: u32,
        depth: Option<f32>,
        stencil: Option<u32>,
    ) {
        let Some(fmt) = self.tex(id).map(|t| t.format) else {
            return;
        };
        self.end_pass();
        let Some(view) = self.clear_view(id, mip, slice) else {
            return;
        };
        self.use_tex(id);
        self.encoder().begin_render_pass(&RenderPassDescriptor {
            label: None,
            color_attachments: &[],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &view,
                depth_ops: Some(Operations {
                    load: depth.map(LoadOp::Clear).unwrap_or(LoadOp::Load),
                    store: StoreOp::Store,
                }),
                stencil_ops: if has_stencil(fmt) {
                    Some(Operations {
                        load: stencil.map(LoadOp::Clear).unwrap_or(LoadOp::Load),
                        store: StoreOp::Store,
                    })
                } else {
                    None
                },
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let Some(t) = self.tex_mut(id) {
            t.writes = t.writes.saturating_add(1);
        }
    }
    fn clear_uav(&mut self, id: u32, values: [u32; 4]) {
        let Some((res, is_buf, a)) = self.view_obj(id).map(|v| (v.res, v.is_buf, v.a)) else {
            return;
        };
        let zero = values.iter().all(|&v| v == 0);
        if is_buf {
            let Some((g, bytes)) = self
                .buf(res)
                .and_then(|b| b.gpu.clone().map(|g| (g, b.bytes)))
            else {
                return;
            };
            self.end_pass();
            if zero {
                self.encoder().clear_buffer(&g, 0, None);
            } else {
                self.flush();
                let data: Vec<u8> = (0..bytes / 4)
                    .flat_map(|i| values[(i & 3) as usize].to_le_bytes())
                    .collect();
                self.queue.write_buffer(&g, 0, &data);
            }
            self.use_buf(res);
            return;
        }
        self.materialize_clears(res);
        let Some((tex, fmt, desc)) = self.tex(res).map(|t| (t.tex.clone(), t.format, t.desc))
        else {
            return;
        };
        let bpt = texel_bytes(fmt);
        if bpt == 0 {
            log_once(
                &format!("clearuav{fmt:?}"),
                &format!("ClearUnorderedAccessView: texture format {fmt:?} not supported"),
            );
            return;
        }
        let (w, h) = ((desc.w >> a).max(1), (desc.h >> a).max(1));
        let layers = if desc.dim == TextureDimension::D3 {
            (desc.d >> a).max(1)
        } else {
            desc.d
        };
        if zero {
            let bpr = (w * bpt).div_ceil(256) * 256;
            let need = (bpr * h) as u64;
            if self
                .zero_src
                .as_ref()
                .map(|z| z.size() < need)
                .unwrap_or(true)
            {
                self.zero_src = Some(self.device.create_buffer(&BufferDescriptor {
                    label: Some("zero"),
                    size: need.max(1 << 20),
                    usage: BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }));
            }
            let z = self.zero_src.clone().unwrap();
            self.end_pass();
            let enc = self.encoder();
            for l in 0..layers {
                enc.copy_buffer_to_texture(
                    TexelCopyBufferInfo {
                        buffer: &z,
                        layout: TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(bpr),
                            rows_per_image: Some(h),
                        },
                    },
                    TexelCopyTextureInfo {
                        texture: &tex,
                        mip_level: a,
                        origin: Origin3d { x: 0, y: 0, z: l },
                        aspect: TextureAspect::All,
                    },
                    Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
            }
            self.use_tex(res);
            self.mark_color_dirty(res);
            return;
        }
        self.flush();
        let mut data = vec![0u8; (w * h * bpt) as usize];
        for i in 0..(w * h) as usize {
            for c in 0..(bpt / 4) as usize {
                data[i * bpt as usize + c * 4..i * bpt as usize + c * 4 + 4]
                    .copy_from_slice(&values[c & 3].to_le_bytes());
            }
        }
        for l in 0..layers {
            self.queue.write_texture(
                TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: a,
                    origin: Origin3d { x: 0, y: 0, z: l },
                    aspect: TextureAspect::All,
                },
                &data,
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * bpt),
                    rows_per_image: Some(h),
                },
                Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    fn sub_of(desc: &TexDesc, sub: u32) -> (u32, u32) {
        let mips = desc.mips + desc.skip;
        ((sub % mips).saturating_sub(desc.skip), sub / mips)
    }
    fn sub_dropped(desc: &TexDesc, sub: u32) -> bool {
        sub % (desc.mips + desc.skip) < desc.skip
    }
    /// Mirror FivePlay's bcPackedUnorm fallback without a costly GPU-CPU
    /// readback. Render to rgba32float (supported in wgpu 30), quantize
    /// normalized floats to u16 on the GPU, and copy into BC1 as raw bits.
    /// Each RGBA16_UNORM texel represents one 64-bit BC1 block.
    #[allow(clippy::too_many_arguments)]
    fn copy_packed_unorm_bc1(
        &mut self,
        src: &Texture,
        src_mip: u32,
        src_layer: u32,
        dst: &Texture,
        dst_mip: u32,
        dst_layer: u32,
        sx: u32,
        sy: u32,
        dx: u32,
        dy: u32,
        w: u32,
        h: u32,
    ) -> bool {
        let src_size = src.size().mip_level_size(src_mip, src.dimension());
        let dst_size = dst.size().mip_level_size(dst_mip, dst.dimension());
        let (w, h) = (
            w.min(src_size.width.saturating_sub(sx))
                .min(dst_size.width.saturating_sub(dx).div_ceil(4)),
            h.min(src_size.height.saturating_sub(sy))
                .min(dst_size.height.saturating_sub(dy).div_ceil(4)),
        );
        if w == 0 || h == 0 {
            return true;
        }
        if dx % 4 != 0 || dy % 4 != 0 {
            log_once(
                "packedbcunaligned",
                "BC1 destination not on a block boundary",
            );
            return false;
        }
        let bytes_per_row = (w as u64 * 8).div_ceil(256) * 256;
        let size = bytes_per_row * h as u64;
        if size > self.device.limits().max_storage_buffer_binding_size as u64 {
            log_once(
                "packedbcbig",
                "BC1 packed fallback exceeds storage-buffer binding limit",
            );
            return false;
        }
        if self.packed_bc_pipeline.is_none() {
            let module = self.device.create_shader_module(ShaderModuleDescriptor {
                label: Some("RGBA16_UNORM to BC1 packed words"),
                source: ShaderSource::Wgsl(include_str!("unorm16_bc_pack.wgsl").into()),
            });
            self.packed_bc_pipeline =
                self.scoped("RGBA16_UNORM BC1 packing compute pipeline", |d| {
                    d.create_compute_pipeline(&ComputePipelineDescriptor {
                        label: Some("RGBA16_UNORM BC1 packing"),
                        layout: None,
                        module: &module,
                        entry_point: Some("main"),
                        compilation_options: Default::default(),
                        cache: None,
                    })
                });
            if self.packed_bc_pipeline.is_none() {
                return false;
            }
        }
        let pipeline = self.packed_bc_pipeline.as_ref().unwrap().clone();
        let source_view = src.create_view(&TextureViewDescriptor {
            base_mip_level: src_mip,
            mip_level_count: Some(1),
            base_array_layer: src_layer,
            array_layer_count: Some(1),
            dimension: Some(TextureViewDimension::D2),
            ..Default::default()
        });
        let params: Vec<u8> = [sx, sy, 0, 0, w, h, (bytes_per_row / 4) as u32, 0]
            .into_iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let info = self.device.create_buffer_init(&util::BufferInitDescriptor {
            label: Some("BC1 packing parameters"),
            contents: &params,
            usage: BufferUsages::UNIFORM,
        });
        let buffer = self.device.create_buffer(&BufferDescriptor {
            label: Some("Packed BC1 block words"),
            size,
            usage: BufferUsages::STORAGE | BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let bg = self.device.create_bind_group(&BindGroupDescriptor {
            label: Some("Packed BC1 block-word inputs"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&source_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: buffer.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: info.as_entire_binding(),
                },
            ],
        });
        self.end_pass();
        {
            let mut pass = self
                .encoder()
                .begin_compute_pass(&ComputePassDescriptor::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(w.div_ceil(8), h.div_ceil(8), 1);
        }
        self.encoder().copy_buffer_to_texture(
            TexelCopyBufferInfo {
                buffer: &buffer,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row as u32),
                    rows_per_image: Some(h),
                },
            },
            TexelCopyTextureInfo {
                texture: dst,
                mip_level: dst_mip,
                origin: Origin3d {
                    x: dx,
                    y: dy,
                    z: dst_layer,
                },
                aspect: TextureAspect::All,
            },
            Extent3d {
                width: (w * 4).min(dst_size.width - dx),
                height: (h * 4).min(dst_size.height - dy),
                depth_or_array_layers: 1,
            },
        );
        log_once(
            "packed-bc1-active",
            "DXGI RGBA16_UNORM -> BC1 with float32 GPU render + compute integer quantization",
        );
        PACKED_BC_COPIES.fetch_add(1, Ordering::Relaxed);
        true
    }
    #[allow(clippy::too_many_arguments)]
    fn copy_region(
        &mut self,
        dst: u32,
        dst_sub: u32,
        dx: u32,
        dy: u32,
        dz: u32,
        src: u32,
        src_sub: u32,
        has_box: bool,
        l: u32,
        t: u32,
        f: u32,
        r: u32,
        b: u32,
        bk: u32,
    ) {
        if self.astc_pending.contains(&src) || self.astc_pending.contains(&dst) {
            self.flush_astc();
        }
        self.materialize_clears(src);
        self.materialize_clears(dst);
        if self.obj(src).is_none() || self.obj(dst).is_none() {
            return;
        }
        self.end_pass();
        if let (Some(sb), Some(db)) = (self.buf(src), self.buf(dst)) {
            let (Some(sg), Some(dg)) = (sb.gpu.clone(), db.gpu.clone()) else {
                return;
            };
            let size = if has_box {
                (r - l) as u64
            } else {
                sb.size.min(db.size)
            };
            let size = size & !3;
            if size > 0 {
                self.encoder().copy_buffer_to_buffer(
                    &sg,
                    if has_box { l as u64 } else { 0 },
                    &dg,
                    dx as u64,
                    size,
                );
            }
            self.use_buf(src);
            self.use_buf(dst);
            return;
        }
        let (Some(s), Some(d)) = (self.tex(src), self.tex(dst)) else {
            return;
        };
        if Self::sub_dropped(&s.desc, src_sub) || Self::sub_dropped(&d.desc, dst_sub) {
            log_once("copyskip", "copy touches a dropped mip level: ignored");
            return;
        }
        if s.astc != d.astc {
            log_once(
                "copyastc",
                "copy between an ASTC-transcoded and a plain texture: ignored",
            );
            return;
        }
        let (ss, ds) = (
            Self::sub_of(&s.desc, src_sub),
            Self::sub_of(&d.desc, dst_sub),
        );
        let (mw, mh, md) = (
            (s.desc.w >> ss.0).max(1),
            (s.desc.h >> ss.0).max(1),
            if s.desc.dim == TextureDimension::D3 {
                (s.desc.d >> ss.0).max(1)
            } else {
                1
            },
        );
        let (w, h, dep) = if has_box {
            (r - l, b - t, bk - f)
        } else {
            (mw, mh, md)
        };
        let three = s.desc.dim == TextureDimension::D3;
        let d3 = d.desc.dim == TextureDimension::D3;
        let (stex, dtex, sf, df, packed_unorm) = (
            s.tex.clone(),
            d.tex.clone(),
            s.format,
            d.format,
            s.packed_unorm,
        );
        if packed_unorm
            && !three
            && !d3
            && matches!(
                df,
                TextureFormat::Bc1RgbaUnorm | TextureFormat::Bc1RgbaUnormSrgb
            )
        {
            let packed = self.copy_packed_unorm_bc1(
                &stex,
                ss.0,
                ss.1,
                &dtex,
                ds.0,
                ds.1,
                if has_box { l } else { 0 },
                if has_box { t } else { 0 },
                dx,
                dy,
                w,
                h,
            );
            if packed {
                self.mark_color_dirty(dst);
                self.use_tex(src);
                self.use_tex(dst);
                if let Some(tex) = self.tex_mut(dst) {
                    tex.writes = tex.writes.saturating_add(1);
                }
            }
            return;
        }
        if sf != df
            && !three
            && !d3
            && (block_bytes(sf) != 0) != (block_bytes(df) != 0)
            && block_bytes(sf).max(block_bytes(df)) == texel_bytes(sf).max(texel_bytes(df))
        {
            let bytes = block_bytes(sf).max(block_bytes(df));
            let s_bc = block_bytes(sf) != 0;
            let (cw, ch) = if s_bc {
                (w.div_ceil(4), h.div_ceil(4))
            } else {
                (w, h)
            };
            let bpr = (cw * bytes).div_ceil(256) * 256;
            let need = (bpr * ch) as u64;
            if self
                .scratch
                .as_ref()
                .map(|x| x.size() < need)
                .unwrap_or(true)
            {
                self.scratch = Some(self.device.create_buffer(&BufferDescriptor {
                    label: Some("scratch"),
                    size: need.max(1 << 16),
                    usage: BufferUsages::COPY_SRC | BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            let sc = self.scratch.clone().unwrap();
            let enc = self.encoder();
            enc.copy_texture_to_buffer(
                TexelCopyTextureInfo {
                    texture: &stex,
                    mip_level: ss.0,
                    origin: Origin3d {
                        x: if has_box { l } else { 0 },
                        y: if has_box { t } else { 0 },
                        z: ss.1,
                    },
                    aspect: TextureAspect::All,
                },
                TexelCopyBufferInfo {
                    buffer: &sc,
                    layout: TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bpr),
                        rows_per_image: Some(ch),
                    },
                },
                Extent3d {
                    width: if s_bc { cw * 4 } else { cw },
                    height: if s_bc { ch * 4 } else { ch },
                    depth_or_array_layers: 1,
                },
            );
            enc.copy_buffer_to_texture(
                TexelCopyBufferInfo {
                    buffer: &sc,
                    layout: TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bpr),
                        rows_per_image: Some(ch),
                    },
                },
                TexelCopyTextureInfo {
                    texture: &dtex,
                    mip_level: ds.0,
                    origin: Origin3d {
                        x: dx,
                        y: dy,
                        z: ds.1,
                    },
                    aspect: TextureAspect::All,
                },
                Extent3d {
                    width: if !s_bc { cw * 4 } else { cw },
                    height: if !s_bc { ch * 4 } else { ch },
                    depth_or_array_layers: 1,
                },
            );
        } else {
            let enc = self.encoder();
            enc.copy_texture_to_texture(
                TexelCopyTextureInfo {
                    texture: &stex,
                    mip_level: ss.0,
                    origin: Origin3d {
                        x: if has_box { l } else { 0 },
                        y: if has_box { t } else { 0 },
                        z: if three {
                            if has_box {
                                f
                            } else {
                                0
                            }
                        } else {
                            ss.1
                        },
                    },
                    aspect: TextureAspect::All,
                },
                TexelCopyTextureInfo {
                    texture: &dtex,
                    mip_level: ds.0,
                    origin: Origin3d {
                        x: dx,
                        y: dy,
                        z: if d3 { dz } else { ds.1 },
                    },
                    aspect: TextureAspect::All,
                },
                Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: if three { dep } else { 1 },
                },
            );
        }
        self.mark_depth_dirty(dst);
        self.mark_color_dirty(dst);
        self.use_tex(src);
        self.use_tex(dst);
        if let Some(t) = self.tex_mut(dst) {
            t.writes = t.writes.saturating_add(1);
        }
    }
    fn copy_resource(&mut self, dst: u32, src: u32) {
        if self.astc_pending.contains(&src) || self.astc_pending.contains(&dst) {
            self.flush_astc();
        }
        self.materialize_clears(src);
        self.materialize_clears(dst);
        if self.buf(src).is_some() {
            self.copy_region(dst, 0, 0, 0, 0, src, 0, false, 0, 0, 0, 0, 0, 0);
            return;
        }
        let (Some(s), Some(d)) = (self.tex(src), self.tex(dst)) else {
            return;
        };
        let (stex, dtex, sd, dd) = (s.tex.clone(), d.tex.clone(), s.desc, d.desc);
        if sd.skip != dd.skip {
            log_once(
                "copyresskip",
                "CopyResource between textures with different dropped mips: ignored",
            );
            return;
        }
        if s.astc != d.astc {
            log_once(
                "copyresastc",
                "CopyResource between an ASTC-transcoded and a plain texture: ignored",
            );
            return;
        }
        if s.packed_unorm
            && matches!(
                d.format,
                TextureFormat::Bc1RgbaUnorm | TextureFormat::Bc1RgbaUnormSrgb
            )
        {
            let layers = sd.d.min(dd.d);
            for layer in 0..layers {
                for mip in 0..sd.mips.min(dd.mips) {
                    let src_sub = layer * (sd.mips + sd.skip) + mip;
                    let dst_sub = layer * (dd.mips + dd.skip) + mip;
                    self.copy_region(dst, dst_sub, 0, 0, 0, src, src_sub, false, 0, 0, 0, 0, 0, 0);
                }
            }
            return;
        }
        self.end_pass();
        let enc = self.encoder();
        for mip in 0..sd.mips.min(dd.mips) {
            let (w, h) = ((sd.w >> mip).max(1), (sd.h >> mip).max(1));
            let layers = if sd.dim == TextureDimension::D3 {
                (sd.d >> mip).max(1)
            } else {
                sd.d
            };
            enc.copy_texture_to_texture(
                TexelCopyTextureInfo {
                    texture: &stex,
                    mip_level: mip,
                    origin: Origin3d::ZERO,
                    aspect: TextureAspect::All,
                },
                TexelCopyTextureInfo {
                    texture: &dtex,
                    mip_level: mip,
                    origin: Origin3d::ZERO,
                    aspect: TextureAspect::All,
                },
                Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: layers,
                },
            );
        }
        self.mark_depth_dirty(dst);
        self.mark_color_dirty(dst);
        self.use_tex(src);
        self.use_tex(dst);
        if let Some(t) = self.tex_mut(dst) {
            t.writes = t.writes.saturating_add(1);
        }
    }
    fn resolve(&mut self, dst: u32, dst_sub: u32, src: u32, src_sub: u32) {
        self.materialize_clears(src);
        self.materialize_clears(dst);
        let (Some(s), Some(d)) = (self.tex(src), self.tex(dst)) else {
            return;
        };
        let (ss, ds) = (
            Self::sub_of(&s.desc, src_sub),
            Self::sub_of(&d.desc, dst_sub),
        );
        let sv = s.tex.create_view(&TextureViewDescriptor {
            base_mip_level: ss.0,
            mip_level_count: Some(1),
            base_array_layer: ss.1,
            array_layer_count: Some(1),
            dimension: Some(TextureViewDimension::D2),
            ..Default::default()
        });
        let dv = d.tex.create_view(&TextureViewDescriptor {
            base_mip_level: ds.0,
            mip_level_count: Some(1),
            base_array_layer: ds.1,
            array_layer_count: Some(1),
            dimension: Some(TextureViewDimension::D2),
            ..Default::default()
        });
        self.end_pass();
        self.encoder().begin_render_pass(&RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &sv,
                depth_slice: None,
                resolve_target: Some(&dv),
                ops: Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Discard,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        self.mark_color_dirty(dst);
        self.use_tex(src);
        self.use_tex(dst);
        if let Some(t) = self.tex_mut(dst) {
            t.writes = t.writes.saturating_add(1);
        }
    }

    fn generate_mips(&mut self, srv_id: u32) {
        let Some(res) = self.view_obj(srv_id).map(|v| v.res) else {
            return;
        };
        self.materialize_clears(res);
        let Some((fmt, desc, tex)) = self.tex(res).map(|t| (t.format, t.desc, t.tex.clone()))
        else {
            return;
        };
        if desc.mips < 2 {
            return;
        }
        if is_depth(fmt) || is_bc(fmt) || desc.dim == TextureDimension::D3 {
            log_once(
                &format!("mips{fmt:?}"),
                &format!("GenerateMips: unsupported format/dimension {fmt:?}"),
            );
            return;
        }
        self.end_pass();
        if !self.mip_pipelines.contains_key(&fmt) {
            let module = self.device.create_shader_module(ShaderModuleDescriptor { label: None, source: ShaderSource::Wgsl(
                "@group(0) @binding(0) var src: texture_2d<f32>;
                 @group(0) @binding(1) var smp: sampler;
                 @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f { var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return vec4f(p[i], 0, 1); }
                 @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                   let dst = max(vec2f(1.0), floor(vec2f(textureDimensions(src, 0)) * 0.5));
                   return textureSampleLevel(src, smp, pos.xy / dst, 0.0);
                 }".into()) });
            let pl = self.simple_pipeline(&module, Some(fmt), None);
            self.mip_pipelines.insert(fmt, pl);
        }
        let pl = self.mip_pipelines[&fmt].clone();
        let dev = self.device.clone();
        let smp = self
            .mip_sampler
            .get_or_insert_with(|| {
                dev.create_sampler(&SamplerDescriptor {
                    mag_filter: FilterMode::Linear,
                    min_filter: FilterMode::Linear,
                    ..Default::default()
                })
            })
            .clone();
        let t = self.tex_mut(res).unwrap();
        if t.mip_passes.is_none() {
            let mut passes = Vec::new();
            for layer in 0..desc.d {
                for mip in 1..desc.mips {
                    let src = tex.create_view(&TextureViewDescriptor {
                        dimension: Some(TextureViewDimension::D2),
                        base_mip_level: mip - 1,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        ..Default::default()
                    });
                    let dst = tex.create_view(&TextureViewDescriptor {
                        dimension: Some(TextureViewDimension::D2),
                        base_mip_level: mip,
                        mip_level_count: Some(1),
                        base_array_layer: layer,
                        array_layer_count: Some(1),
                        ..Default::default()
                    });
                    let bg = dev.create_bind_group(&BindGroupDescriptor {
                        label: None,
                        layout: &pl.get_bind_group_layout(0),
                        entries: &[
                            BindGroupEntry {
                                binding: 0,
                                resource: BindingResource::TextureView(&src),
                            },
                            BindGroupEntry {
                                binding: 1,
                                resource: BindingResource::Sampler(&smp),
                            },
                        ],
                    });
                    passes.push((dst, bg));
                }
            }
            t.mip_passes = Some(passes);
        }
        let passes = t.mip_passes.clone().unwrap();
        let enc = self.encoder();
        for (dst, bg) in &passes {
            let mut p = enc.begin_render_pass(&RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: dst,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            p.set_pipeline(&pl);
            p.set_bind_group(0, bg, &[]);
            p.draw(0..3, 0..1);
        }
        self.use_tex(res);
        self.mark_color_dirty(res);
    }

    /// Reuse *unmapped* staging buffers only. Mapped or in-flight buffers stay
    /// owned by PendingMap until the GPU has finished and the guest has been
    /// notified, so no two readbacks can alias the same destination.
    fn staging_readback(&mut self, size: u64) -> Buffer {
        if let Some(buf) = self.readback_pool.get_mut(&size).and_then(Vec::pop) {
            if self.readback_pool.get(&size).is_some_and(Vec::is_empty) {
                self.readback_pool.remove(&size);
            }
            self.readback_pool_bytes -= size;
            self.readback_pool_items -= 1;
            if *PERF_DIAGNOSTICS {
                self.perf.readback_pool_hits += 1;
            }
            return buf;
        }
        if *PERF_DIAGNOSTICS {
            self.perf.readback_pool_misses += 1;
        }
        self.device.create_buffer(&BufferDescriptor {
            label: Some("pooled readback"),
            size,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        })
    }

    fn recycle_staging_readback(&mut self, buf: Buffer) {
        let size = buf.size();
        // Bounded retained memory. Large screenshot/video copies are never
        // retained and normal small queries reuse the same exact-size buffer.
        if size <= 1 << 20
            && self.readback_pool_items < 48
            && self.readback_pool_bytes.saturating_add(size) <= 8 << 20
        {
            self.readback_pool.entry(size).or_default().push(buf);
            self.readback_pool_bytes += size;
            self.readback_pool_items += 1;
        }
    }

    fn readback(&mut self, p: u64) {
        let mb = self.base;
        let u = move |w: u64| unsafe {
            std::ptr::read_volatile(mb.add(((p + w) * 4) as usize) as *const u32)
        };
        let (src, sub, has_box) = (u(0), u(1), u(2) != 0);
        let (l, t, f, r, b, bk) = (u(3), u(4), u(5), u(6), u(7), u(8));
        let addr = u(9) as u64 + u(10) as u64 * 4294967296;
        let (row_pitch, slice_pitch, is_buf, size) =
            (u(11) as u64, u(12) as u64, u(13) != 0, u(14) as u64);
        let flag = u(15) as u64 + u(16) as u64 * 4294967296;
        self.materialize_clears(src);
        let done = |me: &Self| {
            if flag != 0 {
                atomic(&me.mem, flag).store(0, Ordering::SeqCst);
                let _ = me.mem.atomic_notify(flag, u32::MAX);
            }
        };
        if self.obj(src).is_none() {
            done(self);
            return;
        }
        if is_buf {
            let Some((g, bsize)) = self
                .buf(src)
                .and_then(|bo| bo.gpu.clone().map(|g| (g, bo.size)))
            else {
                done(self);
                return;
            };
            if *PERF_DIAGNOSTICS {
                self.perf.readback_buffers += 1;
            }
            let n = if has_box {
                (r - l) as u64
            } else {
                size.min(bsize)
            };
            let padded = ((n + 3) & !3).max(4);
            let rb = self.staging_readback(padded);
            self.end_pass();
            let from = if has_box { l as u64 } else { 0 };
            let copy = padded.min(g.size().saturating_sub(from)) & !3;
            if copy > 0 {
                self.encoder().copy_buffer_to_buffer(&g, from, &rb, 0, copy);
            }
            self.queue_readback(
                rb,
                MapKind::Readback {
                    flag,
                    rows: vec![(0, addr, n)],
                },
            );
            return;
        }
        let Some((tex, fmt, desc, bc)) = self
            .tex(src)
            .map(|x| (x.tex.clone(), x.format, x.desc, x.bc))
        else {
            done(self);
            return;
        };
        if let Some(bc) = bc {
            log_once(
                &format!("rbbc{bc:?}"),
                &format!("readback of a software-decoded {bc:?} texture: skipped"),
            );
            done(self);
            return;
        }
        if desc.samples > 1 || is_depth(fmt) {
            log_once(
                &format!("rbfmt{fmt:?}"),
                &format!("readback of {fmt:?} not supported"),
            );
            done(self);
            return;
        }
        if Self::sub_dropped(&desc, sub) {
            done(self);
            return;
        }
        if *PERF_DIAGNOSTICS {
            self.perf.readback_textures += 1;
        }
        let (mip, layer) = Self::sub_of(&desc, sub);
        let (mw, mh) = ((desc.w >> mip).max(1), (desc.h >> mip).max(1));
        let three = desc.dim == TextureDimension::D3;
        let md = if three { (desc.d >> mip).max(1) } else { 1 };
        let (bw, bh) = fmt.block_dimensions();
        let bytes = fmt.block_copy_size(None).unwrap_or(4);
        let (x0, y0, z0) = if has_box { (l, t, f) } else { (0, 0, 0) };
        let (w, h, d) = if has_box {
            (r - l, b - t, bk - f)
        } else {
            (mw, mh, md)
        };
        let (bx, by) = (w.div_ceil(bw), h.div_ceil(bh));
        let row_bytes = (bx * bytes) as u64;
        let bpr = row_bytes.div_ceil(256) * 256;
        let rb_size = bpr * by as u64 * d as u64;
        let rb = self.staging_readback(rb_size.max(4));
        self.end_pass();
        self.encoder().copy_texture_to_buffer(
            TexelCopyTextureInfo {
                texture: &tex,
                mip_level: mip,
                origin: Origin3d {
                    x: x0,
                    y: y0,
                    z: if three { z0 } else { layer },
                },
                aspect: TextureAspect::All,
            },
            TexelCopyBufferInfo {
                buffer: &rb,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bpr as u32),
                    rows_per_image: Some(by),
                },
            },
            Extent3d {
                width: bx * bw,
                height: by * bh,
                depth_or_array_layers: if three { d } else { 1 },
            },
        );
        let row_len = if row_pitch != 0 {
            row_bytes.min(row_pitch)
        } else {
            row_bytes
        };
        let end = if size != 0 { addr + size } else { u64::MAX };
        let mut rows = Vec::new();
        for z in 0..d as u64 {
            for row in 0..by as u64 {
                let to = addr + z * slice_pitch + row * row_pitch;
                if to >= end {
                    break;
                }
                rows.push(((z * by as u64 + row) * bpr, to, row_len.min(end - to)));
            }
        }
        if row_len < row_bytes {
            log_once(
                &format!("rbpitch{fmt:?}"),
                &format!(
                    "readback rows of {row_bytes} bytes clamped to the game's pitch {row_pitch} ({fmt:?})"
                ),
            );
        }
        self.queue_readback(rb, MapKind::Readback { flag, rows });
    }

    fn queue_readback(&mut self, buffer: Buffer, kind: MapKind) {
        self.readback_batch.push((buffer, kind));
        // Limit outstanding staging allocations even if the ring contains
        // an unusually long consecutive sequence of readbacks.
        if self.readback_batch.len() >= 8 {
            self.flush_readbacks();
        }
    }

    fn flush_readbacks(&mut self) {
        if !self.readback_batch.is_empty() {
            if *PERF_DIAGNOSTICS {
                self.perf.flush_readback += 1;
            }
            self.flush();
        }
    }

    fn map_pending(&mut self, buf: Buffer, kind: MapKind) {
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        buf.slice(..).map_async(MapMode::Read, move |r| {
            if r.is_err() {
                log("map failed");
            }
            d2.store(true, Ordering::SeqCst);
        });
        self.pending_maps.push(PendingMap {
            buf,
            done,
            kind,
            started: std::time::Instant::now(),
        });
    }

    fn service_completions(&mut self, force_poll: bool) {
        let inflight = self.inflight.load(Ordering::SeqCst);
        if self.pending_maps.is_empty() && inflight == 0 {
            return;
        }
        let phase_start = (*FRAME_PHASES).then(Instant::now);
        // Poll once for both mappings and queue callbacks. Publish all
        // ready query results *after* polling, before the next ring wait.
        if completion_poll_due(
            force_poll,
            self.last_completion_poll.elapsed(),
            *COMPLETION_POLL_INTERVAL,
        ) {
            let _ = self.device.poll(PollType::Poll);
            self.last_completion_poll = Instant::now();
        }
        self.process_maps();
        // Queue callbacks publish their batch before decrementing inflight;
        // the renderer is the sole producer of submissions and consumer of results.
        if inflight != 0 {
            self.apply_query_results();
        }
        if *FRAME_PHASES {
            self.frame_phases.completion_us += phase_us(phase_start);
        }
    }

    fn process_maps(&mut self) {
        let mut i = 0;
        while i < self.pending_maps.len() {
            if !self.pending_maps[i].done.load(Ordering::SeqCst) {
                i += 1;
                continue;
            }
            let pm = self.pending_maps.swap_remove(i);
            let waited = pm.started.elapsed();
            if waited >= Duration::from_millis(200) {
                let label = match &pm.kind {
                    MapKind::Readback { rows, .. } => format!("readback ({} rows)", rows.len()),
                    MapKind::Occlusion { .. } => "occlusion".to_string(),
                };
                log(&format!(
                    "slow map: {label} completed after {:.1} ms",
                    waited.as_secs_f64() * 1000.0
                ));
            }
            {
                let range = pm.buf.slice(..).get_mapped_range().expect("mapped range");
                match &pm.kind {
                    MapKind::Readback { rows, .. } => {
                        for &(from, to, n) in rows {
                            let n = n.min(range.len() as u64 - from.min(range.len() as u64));
                            crate::heapcheck::note(to, n, "gpu readback");
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    range.as_ptr().add(from as usize),
                                    self.base.add(to as usize),
                                    n as usize,
                                );
                            }
                        }
                    }
                    MapKind::Occlusion { list } => {
                        for (offsets, addr, seq) in list {
                            let mut sum = 0u64;
                            for &byte in offsets {
                                let at = byte as usize;
                                if at + 8 <= range.len() {
                                    sum +=
                                        u64::from_le_bytes(range[at..at + 8].try_into().unwrap());
                                }
                            }
                            if sum != 0 {
                                OCCLUSION_NONZERO.fetch_add(1, Ordering::Relaxed);
                            } else {
                                OCCLUSION_ZERO.fetch_add(1, Ordering::Relaxed);
                            }
                            self.query_store(
                                *addr,
                                occlusion_guest_result(Some(sum), *FORCE_OCCLUSION_VISIBLE),
                                *seq,
                            );
                        }
                    }
                }
            }
            pm.buf.unmap();
            if let MapKind::Readback { flag, .. } = pm.kind {
                if flag != 0 {
                    atomic(&self.mem, flag).store(0, Ordering::SeqCst);
                    let _ = self.mem.atomic_notify(flag, u32::MAX);
                }
            }
            self.recycle_staging_readback(pm.buf);
        }
    }

    fn query_store(&mut self, addr: u64, result: u64, seq: u32) {
        if !self.live_queries.contains(&addr) {
            self.stale_query_writes += 1;
            log(&format!(
                "skipped a GPU query result for a deleted query at 0x{addr:x} (total {})",
                self.stale_query_writes
            ));
            return;
        }
        crate::heapcheck::note(addr, 16, "gpu query result");
        atomic(&self.mem, addr + 8).store(result as u32 as i32, Ordering::SeqCst);
        atomic(&self.mem, addr + 12).store((result >> 32) as u32 as i32, Ordering::SeqCst);
        atomic(&self.mem, addr).store(seq as i32, Ordering::SeqCst);
        let _ = self.mem.atomic_notify(addr, u32::MAX);
    }
    fn create_query(&mut self, id: u32, qtype: u32, addr: u64) {
        self.live_queries.insert(addr);
        self.set_obj(
            id,
            Obj::Query(QueryObj {
                qtype,
                addr,
                slots: vec![],
                skipped_draw: false,
            }),
        );
        if self.occlusion_set.is_none() {
            self.occlusion_set = Some(self.device.create_query_set(&QuerySetDescriptor {
                label: None,
                ty: QueryType::Occlusion,
                count: OCCLUSION_CAPACITY,
            }));
        }
    }
    fn is_occlusion(t: u32) -> bool {
        t == 1 || t == 5
    }
    fn begin_occlusion_in_pass(&mut self) {
        let Some(q) = self.occlusion_active else {
            return;
        };
        if self.pass.is_none() || self.occlusion_pass_slot.is_some() {
            return;
        }
        if self.occlusion_next >= OCCLUSION_CAPACITY {
            // Fail open when a frame exhausts query slots. Otherwise a
            // skipped part of the bounding volume can return a false zero,
            // permanently hiding world geometry in later GTA frames.
            if let Some(Obj::Query(query)) = self.obj_mut(q) {
                query.skipped_draw = true;
            }
            OCCLUSION_EXHAUSTED.fetch_add(1, Ordering::Relaxed);
            log_once("qfull", "occlusion query set exhausted");
            return;
        }
        let slot = self.occlusion_next;
        self.occlusion_next += 1;
        if let Some(Obj::Query(qo)) = self.obj_mut(q) {
            qo.slots.push(slot);
        }
        self.pass.as_mut().unwrap().begin_occlusion_query(slot);
        self.occlusion_pass_slot = Some(slot);
    }
    fn begin_query(&mut self, id: u32) {
        let Some(Obj::Query(q)) = self.obj_mut(id) else {
            return;
        };
        if !Self::is_occlusion(q.qtype) {
            return;
        }
        q.slots.clear();
        q.skipped_draw = false;
        self.occlusion_active = Some(id);
        self.begin_occlusion_in_pass();
    }
    fn end_query(&mut self, id: u32, seq: u32) {
        let Some((qtype, addr)) = (match self.obj(id) {
            Some(Obj::Query(q)) => Some((q.qtype, q.addr)),
            _ => None,
        }) else {
            return;
        };
        if Self::is_occlusion(qtype) {
            if self.occlusion_active == Some(id) {
                if self.occlusion_pass_slot.take().is_some() {
                    if let Some(p) = self.pass.as_mut() {
                        p.end_occlusion_query();
                    }
                }
                self.occlusion_active = None;
            }
            let (slots, skipped_draw) = match self.obj_mut(id) {
                Some(Obj::Query(q)) => (std::mem::take(&mut q.slots), q.skipped_draw),
                _ => (vec![], false),
            };
            if skipped_draw {
                OCCLUSION_INCOMPLETE.fetch_add(1, Ordering::Relaxed);
                // Defer completion until the GPU submit, like other event
                // queries. A missing draw is unknown, not occluded.
                self.pending_events.push((id, seq, OCCLUSION_VISIBLE_COUNT));
            } else {
                self.pending_resolve.push((id, seq, slots));
            }
        } else {
            let t = Instant::now().duration_since(*START).as_nanos() as u64;
            self.pending_events
                .push((id, seq, if qtype == 2 { t } else { 1 }));
            let _ = addr;
        }
    }
    fn record_resolves(&mut self) -> Option<PendingMap> {
        let list = std::mem::take(&mut self.pending_resolve);
        let mut layout = Vec::new();
        let mut query_slots = Vec::new();
        for (id, seq, slots) in list {
            let Some(addr) = (match self.obj(id) {
                Some(Obj::Query(q)) => Some(q.addr),
                _ => None,
            }) else {
                continue;
            };
            if slots.is_empty() {
                OCCLUSION_EMPTY.fetch_add(1, Ordering::Relaxed);
                // There was no GPU query slot to resolve, possibly because
                // no pass was opened or slots were exhausted. Reporting zero
                // used to hide entire tiles; instead fail open and complete
                // after preceding GPU work (never synchronously before submit).
                self.pending_events.push((
                    id,
                    seq,
                    occlusion_guest_result(None, *FORCE_OCCLUSION_VISIBLE),
                ));
                continue;
            }
            query_slots.extend_from_slice(&slots);
            layout.push((slots, addr, seq));
        }
        if self.occlusion_next > OCCLUSION_CAPACITY - 256 && self.occlusion_active.is_none() {
            self.occlusion_next = 0;
        }
        let (ranges, bytes) = pack_query_slots(&mut query_slots);
        if bytes == 0 {
            return None;
        }
        let size = bytes.next_power_of_two().max(256);
        // Queue execution is ordered: the resolve scratch can be reused
        // after its recorded copy to a distinct, unmapped staging buffer.
        if self
            .occlusion_resolve_scratch
            .as_ref()
            .is_none_or(|b| b.size() < size)
        {
            self.occlusion_resolve_scratch = Some(self.device.create_buffer(&BufferDescriptor {
                label: Some("occlusion resolve scratch"),
                size,
                usage: BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }));
        }
        let rb = self.occlusion_resolve_scratch.as_ref()?.clone();
        let map = self.staging_readback(size);
        let set = self.occlusion_set.clone()?;
        let enc = self.encoder();
        let mut offsets = [0u64; OCCLUSION_CAPACITY as usize];
        for (range, at) in ranges {
            for slot in range.clone() {
                offsets[slot as usize] = at + u64::from(slot - range.start) * 8;
            }
            enc.resolve_query_set(&set, range, &rb, at);
        }
        let out = layout
            .into_iter()
            .map(|(slots, addr, seq)| {
                (
                    slots
                        .into_iter()
                        .map(|slot| offsets[slot as usize])
                        .collect(),
                    addr,
                    seq,
                )
            })
            .collect();
        enc.copy_buffer_to_buffer(&rb, 0, &map, 0, bytes);
        let done = Arc::new(AtomicBool::new(false));
        Some(PendingMap {
            buf: map,
            done,
            kind: MapKind::Occlusion { list: out },
            started: std::time::Instant::now(),
        })
    }
    fn apply_query_results(&mut self) {
        let done = std::mem::take(&mut *self.query_done.lock().unwrap());
        for (addr, v, seq) in done.results {
            self.query_store(addr, v, seq);
        }
        // A callback is not finished from the guest's perspective until its
        // results have been written. Keep the short idle wait active until
        // that point, even if a callback fires just before atomic_wait32.
        if done.batches != 0 {
            self.inflight.fetch_sub(done.batches, Ordering::SeqCst);
        }
    }
    fn on_submitted(&mut self) {
        if !self.pending_events.is_empty() {
            let evs = std::mem::take(&mut self.pending_events);
            let mem = self.mem.clone();
            self.inflight.fetch_add(1, Ordering::SeqCst);
            let addrs: Vec<(u64, u64, u32)> = evs
                .iter()
                .filter_map(|(id, seq, v)| match self.obj(*id) {
                    Some(Obj::Query(q)) => Some((q.addr, *v, *seq)),
                    _ => None,
                })
                .collect();
            let results = self.query_done.clone();
            let ring = self.ring;
            self.queue.on_submitted_work_done(move || {
                results.lock().unwrap().complete(addrs);
                let _ = mem.atomic_notify(ring, u32::MAX);
            });
        }
    }

    fn set_uav_counter(&mut self, uav: u32, value: u32) {
        let Some(res) = self.view_obj(uav).filter(|v| v.is_buf).map(|v| v.res) else {
            return;
        };
        if self.buf(res).is_none() {
            return;
        }
        if self.counter_src.is_none() {
            self.counter_src = Some(self.device.create_buffer(&BufferDescriptor {
                label: Some("counter src"),
                size: 1024 * 4,
                usage: BufferUsages::COPY_SRC | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if self.counter_slot >= 1024 {
            self.flush();
        }
        let slot = self.counter_slot as u64;
        self.counter_slot += 1;
        let src = self.counter_src.clone().unwrap();
        self.queue
            .write_buffer(&src, slot * 4, &value.to_le_bytes());
        self.end_pass();
        let Some(cb) = self.counter_buffer(res) else {
            return;
        };
        self.encoder()
            .copy_buffer_to_buffer(&src, slot * 4, &cb, 0, 4);
        self.use_buf(res);
    }
    fn copy_counter(&mut self, dst: u32, offset: u64, uav: u32) {
        let Some(res) = self.view_obj(uav).filter(|v| v.is_buf).map(|v| v.res) else {
            return;
        };
        let Some(dg) = self.buf(dst).and_then(|b| b.gpu.clone()) else {
            return;
        };
        let Some(cb) = self.counter_buffer(res) else {
            return;
        };
        self.end_pass();
        self.encoder().copy_buffer_to_buffer(&cb, 0, &dg, offset, 4);
        self.use_buf(dst);
        self.use_buf(res);
    }

    fn present(&mut self, id: u32) {
        self.materialize_clears(id);
        self.frame_size = self
            .tex(id)
            .map(|t| (t.desc.w, t.desc.h))
            .unwrap_or(self.frame_size);
        let visible = !OCCLUDED.load(Ordering::Relaxed);
        if let (Some(t), Some(_), true) = (self.tex(id), self.surface.as_ref(), visible) {
            let (w, h) = (t.desc.w, t.desc.h);
            let tex = t.tex.clone();
            let size = self.surface.as_ref().unwrap().1.inner_size();
            if size.width == 0 || size.height == 0 {
                self.flush();
                return;
            }
            let viewport = crate::app::content_viewport(size.width, size.height, w, h);
            self.end_pass();
            if self.surface_size != (size.width, size.height) {
                let (surface, window) = self.surface.as_ref().unwrap();
                let caps = surface.get_capabilities(&self.adapter);
                surface.configure(
                    &self.device,
                    &SurfaceConfiguration {
                        usage: TextureUsages::RENDER_ATTACHMENT,
                        format: self.surface_format,
                        width: size.width,
                        height: size.height,
                        present_mode: if caps.present_modes.contains(&PresentMode::Mailbox) {
                            PresentMode::Mailbox
                        } else {
                            PresentMode::Fifo
                        },
                        desired_maximum_frame_latency: 2,
                        alpha_mode: caps.alpha_modes[0],
                        view_formats: vec![],
                        color_space: SurfaceColorSpace::Auto,
                    },
                );
                self.surface_size = (size.width, size.height);
                log(&format!(
                    "surface configured {}x{} (game buffer {w}x{h}) {:?}",
                    size.width, size.height, self.surface_format
                ));
                window.request_redraw();
            }
            if self.blit.is_none() {
                let module = self.device.create_shader_module(ShaderModuleDescriptor {
                    label: Some("blit"),
                    source: ShaderSource::Wgsl(include_str!("present.wgsl").into()),
                });
                self.blit = Some(self.simple_pipeline(&module, Some(self.surface_format), None));
            }
            let blit = self.blit.clone().unwrap();
            let dev = self.device.clone();
            let bg = {
                let t = self.tex_mut(id).unwrap();
                t.blit_bg
                    .get_or_insert_with(|| {
                        let v = tex.create_view(&TextureViewDescriptor {
                            dimension: Some(TextureViewDimension::D2),
                            base_mip_level: 0,
                            mip_level_count: Some(1),
                            base_array_layer: 0,
                            array_layer_count: Some(1),
                            ..Default::default()
                        });
                        dev.create_bind_group(&BindGroupDescriptor {
                            label: None,
                            layout: &blit.get_bind_group_layout(0),
                            entries: &[BindGroupEntry {
                                binding: 0,
                                resource: BindingResource::TextureView(&v),
                            }],
                        })
                    })
                    .clone()
            };
            let perf_acquire = Instant::now();
            let frame = match self.surface.as_ref().unwrap().0.get_current_texture() {
                CurrentSurfaceTexture::Success(f) | CurrentSurfaceTexture::Suboptimal(f) => Some(f),
                other => {
                    log_once(
                        "surface",
                        &format!("surface texture unavailable: {other:?}"),
                    );
                    self.surface_size = (0, 0);
                    None
                }
            };
            if *PERF_DIAGNOSTICS {
                self.perf.acquire_ms += perf_acquire.elapsed().as_secs_f64() * 1000.0;
            }
            if *FRAME_PHASES {
                self.frame_phases.acquire_us += perf_acquire.elapsed().as_micros() as u64;
            }
            if let Some(frame) = frame {
                let view = frame.texture.create_view(&TextureViewDescriptor::default());
                self.use_tex(id);
                {
                    let enc = self.encoder();
                    let mut p = enc.begin_render_pass(&RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(RenderPassColorAttachment {
                            view: &view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: Operations {
                                load: LoadOp::Clear(Color::BLACK),
                                store: StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    p.set_pipeline(&blit);
                    p.set_viewport(viewport.0, viewport.1, viewport.2, viewport.3, 0.0, 1.0);
                    p.set_bind_group(0, &bg, &[]);
                    p.draw(0..3, 0..1);
                }
                self.flush();
                let phase_start = (*FRAME_PHASES).then(Instant::now);
                self.queue.present(frame);
                if *FRAME_PHASES {
                    self.frame_phases.present_us += phase_us(phase_start);
                    let now = Instant::now();
                    let elapsed = now.duration_since(self.phase_frame_start).as_micros() as u64;
                    let phases = std::mem::take(&mut self.frame_phases);
                    self.phase_frame_start = now;
                    if elapsed > 16667 && crate::bridge::world_ready() {
                        log(&format!("frame-phases: frame={} total_us={} idle_us={} upload_us={} finish_us={} submit_us={} acquire_us={} present_us={} fence_us={} completion_us={} maintenance_us={} flushes={}",self.presents,elapsed,phases.idle_us,phases.upload_us,phases.finish_us,phases.submit_us,phases.acquire_us,phases.present_us,phases.fence_us,phases.completion_us,phases.maintenance_us,phases.flushes));
                    }
                }
                crate::bridge::presented();
            } else {
                self.flush();
            }
        } else {
            self.flush();
        }
        let phase_start = (*FRAME_PHASES).then(Instant::now);
        self.collect_pipelines();
        if *PERF_DIAGNOSTICS {
            let frame_ms = self.perf_frame_start.elapsed().as_secs_f64() * 1000.0;
            self.perf.frames += 1;
            self.perf.frame_ms += frame_ms;
            self.perf.max_frame_ms = self.perf.max_frame_ms.max(frame_ms);
            self.perf_frame_start = Instant::now();
        }
        self.presents += 1;
        SKIPPED_DRAWS.store(self.skipped, Ordering::Relaxed);
        PENDING_PIPELINE_DRAWS.store(self.pending_skips, Ordering::Relaxed);
        VALIDATION_ERRORS.store(self.errors.load(Ordering::Relaxed), Ordering::Relaxed);
        LIVE_PIPELINES.store(self.pipelines.len() as u64, Ordering::Relaxed);
        static LEARN_RECIPES: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            matches!(
                std::env::var("WGR_HOT_PIPELINES").as_deref(),
                Ok("1" | "learn")
            )
        });
        if self.presents.is_multiple_of(120)
            && crate::bridge::world_ready()
            && *PIPE_CACHE
            && *LEARN_RECIPES
        {
            self.save_hot_recipes();
        }
        if self.presents.is_multiple_of(60) {
            self.flush_recipe_batch();
        }
        // Streaming can leave thousands of obsolete groups holding resource
        // handles. Drop only groups not used in the last 120 frames, well
        // beyond the GPU's in-flight uniform ring.
        if self.presents.is_multiple_of(60) && self.bind_groups.len() > 4096 {
            let oldest = self.presents.saturating_sub(120);
            self.bind_groups.retain(|_, (_, _, frame)| *frame >= oldest);
        }
        self.pipe_wait_left = PIPELINE_WAIT;
        PRESENTS.store(self.presents, Ordering::Relaxed);
        self.log_fps();

        self.frame_slot_done[self.ubo_slot] = self.last_submit.clone();
        if *SHARED_CPU_STAGE {
            recycle_cpu_stage(&mut self.ubo_slots[self.ubo_slot], &mut self.ubo_cpu_spares);
        }
        self.ubo_slot = (self.ubo_slot + 1) % *UNIFORM_FRAME_SLOTS;
        // Reusing dynamic offsets is only safe within the same logical frame.
        // Other frame slots can be concurrently owned by the GPU.
        self.packed_uniform_cache.clear();
        self.ubo_chunk = 0;
        self.ubo_off = 0;
        if *FRAME_PHASES {
            self.frame_phases.maintenance_us += phase_us(phase_start);
        }
        if let Some(idx) = self.frame_slot_done[self.ubo_slot].take() {
            let fence_start = Instant::now();
            let _ = self.device.poll(PollType::Wait {
                submission_index: Some(idx),
                timeout: None,
            });
            if *PERF_DIAGNOSTICS {
                self.perf.fence_wait_ms += fence_start.elapsed().as_secs_f64() * 1000.0;
            }
            if *FRAME_PHASES {
                self.frame_phases.fence_us += fence_start.elapsed().as_micros() as u64;
            }
        }
        self.service_completions(true);
    }

    fn log_fps(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.fps_t0).as_secs_f64();
        if dt >= 10.0 {
            if *RING_STATS || *SHARED_CPU_STAGE || *MEM_STATS {
                let stage_bytes: usize = self
                    .ubo_slots
                    .iter()
                    .flatten()
                    .map(|c| c.stage.capacity())
                    .sum::<usize>()
                    + self.ubo_cpu_spares.iter().map(Vec::capacity).sum::<usize>();
                let gpu_ring_bytes = self.ubo_shared.len() as u64
                    * *UNIFORM_CHUNK_BYTES
                    * *UNIFORM_FRAME_SLOTS as u64;
                periodic_stats(move || {
                    log(&format!("uniform ring memory: cpu_stage_bytes={stage_bytes} gpu_ring_bytes={gpu_ring_bytes}"))
                });
            }
            let frames = self.presents - self.fps_n0;
            let resident = if *MEM_STATS {
                format!(" ({} MB resident)", crate::heap_resident_mb())
            } else {
                String::new()
            };
            let malloc = if *MEM_STATS {
                format!(", malloc {} MB", crate::malloc_mb())
            } else {
                String::new()
            };
            let gpu_memory = if cfg!(windows) {
                // The Windows platform shim returns zero because it does not
                // query GPU residency. Zero must not be shown as a measurement.
                "não medido".to_string()
            } else {
                format!("{} MB", crate::gpu_allocated_mb())
            };
            let fps = frames as f64 / dt;
            let heap = crate::RT
                .get()
                .map(|r| r.mem.data_size() >> 20)
                .unwrap_or(0);
            let (sw, sh) = self.surface_size;
            let (fw, fh) = self.frame_size;
            let clears = self.clears_folded;
            let draws = (self.draws - self.fps_d0) / frames.max(1);
            let pending = self.pending_skips - self.pending_skips0;
            let submits = (self.submits - self.submits0) as f64 / frames.max(1) as f64;
            let passes = (self.passes - self.passes0) as f64 / frames.max(1) as f64;
            let skipped = self.skipped;
            let pipelines = self.pipe_creates;
            let groups = self.bind_groups.len();
            let errors = self.errors.load(Ordering::Relaxed);
            let report = move || {
                log(&format!("fps: {fps:.1} ({} MB memory, game heap {heap} MB{resident}, gpu {gpu_memory}, compressed {} MB{malloc}, surface {sw}x{sh} game {fw}x{fh}, {frames} frames, {clears} clears folded, {draws} draws/frame, {pending} draws waiting for a compiling pipeline, {submits:.1} submits/frame, {passes:.1} passes/frame, {skipped} skipped total, pipelines {pipelines}, bind groups cached {groups}, validation errors {errors})", crate::footprint_mb(),crate::compressed_mb()))
            };
            // Preserve the ordering of verbose diagnostic blocks. Normal
            // gameplay uses only a snapshot of the counters on this thread.
            if *PERF_DIAGNOSTICS || *MEM_STATS {
                report();
            } else {
                periodic_stats(report);
            }
            if *PERF_DIAGNOSTICS {
                let n = self.perf.frames.max(1) as f64;
                log(&format!(
                    "perf: frames={} mean_frame_ms={:.2} max_frame_ms={:.2} fence_wait_ms/frame={:.2} submit_ms/frame={:.2} acquire_ms/frame={:.2} bind_group_ms/frame={:.2} bind_hit={} bind_miss={} bind_trims={} staged_buffer_updates={} upload_fallback_flushes={} uniform_hits={} uniform_misses={} uniform_mib_saved={:.1} flush_sync={} flush_destroy={} flush_texture={} flush_readback={} flush_idle_query={} uniform_cache={}",
                    self.perf.frames,
                    self.perf.frame_ms / n,
                    self.perf.max_frame_ms,
                    self.perf.fence_wait_ms / n,
                    self.perf.submit_ms / n,
                    self.perf.acquire_ms / n,
                    self.perf.bind_group_ms / n,
                    self.perf.bind_hits,
                    self.perf.bind_misses,
                    self.perf.bind_trims,
                    self.perf.staged_buffer_updates,
                    self.perf.upload_fallback_flushes,
                    self.perf.uniform_cache_hits,
                    self.perf.uniform_cache_misses,
                    self.perf.uniform_bytes_saved as f64 / (1 << 20) as f64,
                    self.perf.flush_sync,
                    self.perf.flush_destroy,
                    self.perf.flush_texture_upload,
                    self.perf.flush_readback,
                    self.perf.flush_idle_query,
                    self.uniform_cache_on
                ));
                log(&format!("perf-encode: finish_ms/frame={:.2} queue_submit_ms/frame={:.2} uniform_upload_ms/frame={:.2}", self.perf.finish_ms / n, self.perf.submit_ms / n, self.perf.uniform_upload_ms / n));
                log(&format!(
                    "perf-local: local_bind_hits={}",
                    self.perf.local_bind_hits
                ));
                log(&format!(
                    "perf-ops: draws={} draw_ms/frame={:.2} readbacks={} readback_ms/frame={:.2} dispatch_ms/frame={:.2} buffer_upload_ms/frame={:.2} texture_upload_ms/frame={:.2} idle_wait_ms/frame={:.2} readback_pool_hits={} readback_pool_misses={} buffer_readbacks={} texture_readbacks={}",
                    self.perf.opcode_calls[32],
                    self.perf.opcode_ns[32] as f64 / 1_000_000.0 / n,
                    self.perf.opcode_calls[42],
                    self.perf.opcode_ns[42] as f64 / 1_000_000.0 / n,
                    self.perf.opcode_ns[39] as f64 / 1_000_000.0 / n,
                    (self.perf.opcode_ns[12] + self.perf.opcode_ns[47]) as f64 / 1_000_000.0 / n,
                    self.perf.opcode_ns[13] as f64 / 1_000_000.0 / n,
                    self.perf.idle_wait_ns as f64 / 1_000_000.0 / n,
                    self.perf.readback_pool_hits,
                    self.perf.readback_pool_misses,
                    self.perf.readback_buffers,
                    self.perf.readback_textures,
                ));
                self.perf = PerfCounters::default();
            }
            if std::env::var_os("MUGUET_DIAG_OCCLUSION_VISIBLE").is_some() {
                log(&format!(
                    "occlusion diagnostic: visible={} zero={} empty={} incomplete={} exhausted={} force_visible={}",
                    OCCLUSION_NONZERO.load(Ordering::Relaxed),
                    OCCLUSION_ZERO.load(Ordering::Relaxed),
                    OCCLUSION_EMPTY.load(Ordering::Relaxed),
                    OCCLUSION_INCOMPLETE.load(Ordering::Relaxed),
                    OCCLUSION_EXHAUSTED.load(Ordering::Relaxed),
                    *FORCE_OCCLUSION_VISIBLE
                ));
            }
            if *TEXTURE_DIAGNOSTICS {
                log(&format!(
                    "unorm16 fallback counters: textures={} gpu_bc1_copies={} eager_clears={}",
                    PACKED_UNORM_TEXTURES.load(Ordering::Relaxed),
                    PACKED_BC_COPIES.load(Ordering::Relaxed),
                    *EAGER_CLEARS
                ));
            }
            if *MEM_STATS {
                let mut by: Vec<(TextureFormat, u64, u64, u64)> = Vec::new();
                for (f, p, e) in self.bc_live.values() {
                    match by.iter_mut().find(|x| x.0 == *f) {
                        Some(x) => {
                            x.1 += 1;
                            x.2 += p;
                            x.3 += e;
                        }
                        None => by.push((*f, 1, *p, *e)),
                    }
                }
                by.sort_by_key(|x| std::cmp::Reverse(x.2));
                let parts: Vec<String> = by
                    .iter()
                    .map(|(f, n, p, e)| {
                        format!(
                            "{f:?} {n} tex {} MB{}",
                            p >> 20,
                            if *e > 0 {
                                format!(" (expanded {} MB)", e >> 20)
                            } else {
                                String::new()
                            }
                        )
                    })
                    .collect();
                log(&format!("bc textures: {}", parts.join(", ")));
            }
            let report = if *MEM_STATS {
                self.instance.generate_report()
            } else {
                None
            };
            if let Some(r) = report {
                let h = &r.hub;
                log(&format!(
                    "live wgpu objects: buffers {} textures {} views {} bind groups {} samplers {} pipelines {} | engine objects {} (slots {})",
                    h.buffers.num_kept_from_user,
                    h.textures.num_kept_from_user,
                    h.texture_views.num_kept_from_user,
                    h.bind_groups.num_kept_from_user,
                    h.samplers.num_kept_from_user,
                    h.render_pipelines.num_kept_from_user,
                    self.objs.iter().filter(|o| o.is_some()).count(),
                    self.objs.len()
                ));
            }
            self.submits0 = self.submits;
            self.pending_skips0 = self.pending_skips;
            self.passes0 = self.passes;
            self.fps_t0 = now;
            self.fps_n0 = self.presents;
            self.fps_d0 = self.draws;
        }
    }
    fn log_stats(&self) {
        log(&format!(
            "stats: draws {} (skipped {}), presents {}, objects {}, pipelines {}",
            self.draws,
            self.skipped,
            self.presents,
            self.objs.iter().filter(|o| o.is_some()).count(),
            self.pipelines.len()
        ));
    }
}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn format_id(f: TextureFormat) -> i64 {
    let s = format!("{f:?}");
    let mut h: i64 = 1469598103934665603u64 as i64;
    for b in s.bytes() {
        h = (h ^ b as i64).wrapping_mul(1099511628211);
    }
    h
}

fn blend_for(state: Option<&StateObj>, rt: usize) -> (Option<BlendState>, ColorWrites) {
    let Some(s) = state else {
        return (None, ColorWrites::ALL);
    };
    let w = &s.words;
    let g = |i: usize| w.get(i).copied().unwrap_or(0);
    let r = if g(1) != 0 { rt } else { 0 };
    let q = 2 + r * 8;
    let write = ColorWrites::from_bits_truncate(g(q + 7) & 0xf);
    if g(q) == 0 {
        return (None, write);
    }
    (
        Some(BlendState {
            color: BlendComponent {
                src_factor: blend_factor(g(q + 1), BlendFactor::One),
                dst_factor: blend_factor(g(q + 2), BlendFactor::Zero),
                operation: blend_op(g(q + 3)),
            },
            alpha: BlendComponent {
                src_factor: blend_factor(g(q + 4), BlendFactor::One),
                dst_factor: blend_factor(g(q + 5), BlendFactor::Zero),
                operation: blend_op(g(q + 6)),
            },
        }),
        write,
    )
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cur = c.source();
    }
    s
}

// WebGPU has no geometry stage to provide radar edge distances at location 5.
// Retain texture/depth/clipping and use full edge coverage instead.
fn radar_compat(source: &str) -> Option<String> {
    let text = source
        .replace(", v5 : vec4<f32>", "")
        .replace(", @location(5u) v5 : vec4<f32>", "")
        .replace(", v3, v5);", ", v3);");
    let edge = Regex::new(r"r0\.y = min\(v5\.y, v5\.x\);\s*r0\.y = clamp\(min\(r0\.yyyy, v5\.xyz\.zzzz\)\.y, 0\.0f, 1\.0f\);").unwrap();
    let text = edge.replace(&text, "r0.y = 1.0f;").into_owned();
    if Regex::new(r"\bv5\b").unwrap().is_match(&text) {
        log_once(
            "radar_compat",
            "unexpected radar edge input; skipping incompatible shader",
        );
        None
    } else {
        Some(text)
    }
}
