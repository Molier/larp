//! The colour of a presented frame without the title's interface, for
//! frame generation's UI exclusion (DLSS-G's `DLSSG.HUDLess`, FSR's
//! `hudless`): where the interface is drawn into the texture the title
//! presents by one triangle of the interface composite, the texture as it
//! is before that draw is copied into one of our textures in front of it,
//! and the present after the list's submission tags the frame with the
//! copy. Mirrors `victory-gpu`'s `streamline.rs` hudless capture.
//!
//! A copy is recorded by [`before_target_draw`], called from
//! `crate::draw` before a draw into a single colour target with no
//! depth, while frame generation is on ([`wanted`]): the target is one
//! the title presents ([`SHOWN`]) and the draw is the title's interface
//! composite ([`INTERFACE_COMPOSITE`]; `triangle`: one triangle, one
//! instance). One copy a list ([`crate::host::HostList::hudless`]); a
//! list that recorded one has it taken at its submission
//! ([`submitted`], from `crate::host`), and the present of its target
//! ([`presented`], from `crate::dlssfg`) takes the first copy submitted
//! for it since the target's last present.
//!
//! The hero composite's scissor ([`HERO_COMPOSITE`]) leaves a cinematic's
//! bars unwritten on the texture the title presents; the scissor is kept
//! for the present ([`take_bars`]), which repaints the bars on the frames
//! generated from the texture.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_TEXTURE_COPY_LOCATION,
    D3D12_TEXTURE_COPY_LOCATION_0, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::HostPipeline;

/// The title's interface composite where the interface is no plane of the
/// present: one triangle that blends the interface target over the
/// frame's colour, the frame's last draw into the texture it presents.
/// The hashes are the shaders' content hashes (`pipeline.rs` `Shader::hash`,
/// blake3's first 16 hex digits), as `victory-gpu` names the same draw.
pub(crate) const INTERFACE_COMPOSITE: [&str; 2] = ["0602c2384acbb3b2", "a78d088fa55aa495"];
pub(crate) const HDR_INTERFACE_COMPOSITE: [&str; 2] = ["88f437208de70cbf", "6cf64d35bc433830"];
pub(crate) const HDR_DISPLAY_OUTPUT: [&str; 2] = ["8652ce3974dde3c4", "76cf21306691cd0c"];
pub(crate) const HDR_UI_TABLE_SLOT: u8 = 0;
pub(crate) const HDR_UI_TABLE_INDEX: usize = 1;
pub(crate) const HDR_SCENE_TABLE_SLOT: u8 = 0;
pub(crate) const HDR_SCENE_TABLE_INDEX: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PipelineKind { Other, SdrInterfaceComposite, HdrInterfaceComposite, HdrDisplayOutput }

pub(crate) fn classify(stages: &[crate::pipeline::host::Stage]) -> PipelineKind {
    classify_hashes(stages.iter().map(|s| s.shader.hash.as_str()))
}

pub(crate) fn classify_hashes<'a>(hashes: impl IntoIterator<Item = &'a str>) -> PipelineKind {
    let [mut sdr, mut ui, mut out] = [0u8; 3];
    for h in hashes {
        for (pair, bits) in [(INTERFACE_COMPOSITE, &mut sdr), (HDR_INTERFACE_COMPOSITE, &mut ui), (HDR_DISPLAY_OUTPUT, &mut out)] {
            if h == pair[0] { *bits |= 1; } else if h == pair[1] { *bits |= 2; }
        }
    }
    match [sdr == 3, ui == 3, out == 3] {
        [true, _, _] => PipelineKind::SdrInterfaceComposite,
        [_, true, _] => PipelineKind::HdrInterfaceComposite,
        [_, _, true] => PipelineKind::HdrDisplayOutput,
        _ => PipelineKind::Other,
    }
}

/// The title's hero composite where the interface is no plane of the
/// present: the draw that puts the scene into the texture the title
/// presents, before the interface composite. Its scissor leaves the bars
/// of a cinematic's aspect unwritten — they stay the target's clear
/// colour on the title's picture — and the scissor of each such draw
/// into a presented texture is kept for the present ([`take_bars`]),
/// which repaints them on the frames generated from it. The hashes are
/// of frames 9190/10055's captures (F7).
pub(crate) const HERO_COMPOSITE: [&str; 2] = ["7affbd5bbaa830f3", "7c649c422f6208e4"];

/// Whether draws are looked at for the colour without the interface:
/// frame generation is on (`crate::dlssfg`), and the capture has not been
/// switched off with `LARP_FG_HUDLESS=0` (the escape hatch if the composite
/// detection ever misbehaves on a machine: frame generation then works
/// exactly as it did before this capture existed).
#[inline]
pub(crate) fn wanted() -> bool {
    static OFF: AtomicBool = AtomicBool::new(false);
    static CHECKED: AtomicBool = AtomicBool::new(false);
    if !CHECKED.load(Ordering::Relaxed) {
        let off = std::env::var("LARP_FG_HUDLESS")
            .is_ok_and(|v| matches!(v.trim(), "0" | "off" | "false" | "no"));
        OFF.store(off, Ordering::Relaxed);
        CHECKED.store(true, Ordering::Relaxed);
        if off {
            tracing::info!("hudless: LARP_FG_HUDLESS=0, interface capture off");
        }
    }
    !OFF.load(Ordering::Relaxed) && crate::dlssfg::generated_each() != 0
}

/// Controls exact Pass 1 interface-layer capture and compositing (`LARP_FG_UI_LAYER`):
/// - `auto` (default): capture Pass 1's UI layer (`Table s0+8`) and composite it over
///   generated HDR10 frames for FSR, DittoSR, and MVFG (and NGX when `LARP_FG_HUD_RECOMPOSITE=1`).
/// - `1`/`on`/`true`/`yes`: force exact UI-layer compositing on for all generators (including NGX).
/// - `0`/`off`/`false`/`no`: disable UI-layer capture and fall back to existing paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiLayerMode {
    Auto,
    On,
    Off,
}

fn parse_ui_layer_mode(raw: Option<&str>) -> Result<UiLayerMode, ()> {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("auto") => Ok(UiLayerMode::Auto),
        Some("1" | "on" | "true" | "yes") => Ok(UiLayerMode::On),
        Some("0" | "off" | "false" | "no") => Ok(UiLayerMode::Off),
        Some(_) => Err(()),
    }
}

pub(crate) fn ui_layer_mode() -> UiLayerMode {
    static MODE: OnceLock<UiLayerMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let raw = std::env::var("LARP_FG_UI_LAYER").ok();
        match parse_ui_layer_mode(raw.as_deref()) {
            Ok(mode) => {
                if mode == UiLayerMode::Off {
                    tracing::info!("hudless: LARP_FG_UI_LAYER=0, exact interface layer capture off");
                } else if mode == UiLayerMode::On {
                    tracing::info!("hudless: LARP_FG_UI_LAYER=1, exact interface layer capture forced on");
                }
                mode
            }
            Err(()) => {
                tracing::warn!(
                    value = raw.as_deref().unwrap_or(""),
                    "hudless: LARP_FG_UI_LAYER not recognized; using auto (on for HDR10 FSR/DittoSR/MVFG)"
                );
                UiLayerMode::Auto
            }
        }
    })
}

#[inline]
pub(crate) fn ui_layer_wanted() -> bool {
    ui_layer_mode() != UiLayerMode::Off
}

/// A snapshot of Pass 1's (`HDR_INTERFACE_COMPOSITE`) interface layer (`Table s0+8`),
/// resting in `NON_PIXEL_SHADER_RESOURCE` for `mvfg::interface_layer` (`PASS == 8`).
/// Held behind `Arc` in `UI_POOL`, in `SCENE_RING`/`HUD_RING`, on the recording `HostList`,
/// and in `dlssfg`'s `retire_gen` until GPU completion; a pool slot is reusable iff
/// `Arc::strong_count == 1`.
#[derive(Clone, Debug)]
pub(crate) struct UiLayer {
    pub(crate) texture: Arc<ID3D12Resource>,
    pub(crate) size: [u32; 2],
    pub(crate) format: DXGI_FORMAT,
    pub(crate) mapping: Option<u32>,
}

/// Source texture resolved from `HDR_INTERFACE_COMPOSITE`'s `Table s0+8`.
pub(crate) type UiSource = (Arc<crate::resource::HostTexture>, Option<DXGI_FORMAT>, Option<u32>);

/// Maximum snapshots kept per lazy `ArcPool` (3–4 in normal pipelining; capped at 6).
const POOL_MAX: usize = 6;

/// Lazy refcount-checked ring pool of GPU snapshots (`Arc::strong_count == 1` => GPU-idle).
struct ArcPool<T> {
    size: [u32; 2],
    format: i32,
    render_target: bool,
    slots: Vec<Arc<T>>,
    next: usize,
}

impl<T> ArcPool<T> {
    const fn new() -> Self {
        Self { size: [0, 0], format: 0, render_target: false, slots: Vec::new(), next: 0 }
    }

    fn acquire(
        &mut self,
        size: [u32; 2],
        format: i32,
        render_target: bool,
        make: impl FnOnce() -> Option<T>,
    ) -> Result<Arc<T>, ReserveErr> {
        if self.size != size || self.format != format || (render_target && !self.render_target) {
            self.slots.clear();
            self.size = size;
            self.format = format;
            self.render_target = render_target;
            self.next = 0;
        }
        let n = self.slots.len();
        for offset in 0..n {
            let idx = (self.next + offset) % n;
            if Arc::strong_count(&self.slots[idx]) == 1 {
                self.next = (idx + 1) % n;
                return Ok(self.slots[idx].clone());
            }
        }
        if n >= POOL_MAX {
            return Err(ReserveErr::Busy);
        }
        let tex = Arc::new(make().ok_or(ReserveErr::AllocFailed)?);
        self.slots.push(tex.clone());
        self.next = 0;
        Ok(tex)
    }
}

static UI_POOL: Mutex<ArcPool<ID3D12Resource>> = Mutex::new(ArcPool::new());

/// Persistent single-slot clean HDR scene snapshot per `(src_addr, size, format)`.
/// Resting in `PIXEL_SHADER_RESOURCE`: Pass 1 copies the clean scene into it before the
/// UI composite (`PSR -> COPY_DEST -> PSR`), and Pass 2 replays `HDR_DISPLAY_OUTPUT`
/// reading it (`PSR`), regardless of which worker thread records first on the CPU.
/// GPU ordering is enforced on `queues[GRAPHICS]` (`List_Pass1` executes before `List_Pass2`),
/// and submission-time freshness (`HudState::fresh_snaps`) prevents a Pass 2 without Pass 1
/// from ever producing a stale HUD-less frame.
struct SceneSnap<T> {
    src_addr: usize,
    size: [u32; 2],
    format: i32,
    texture: T,
}

struct SceneSnaps<T> {
    entries: Vec<SceneSnap<T>>,
}

impl<T> SceneSnaps<T> {
    const fn new() -> Self {
        Self { entries: Vec::new() }
    }
}

impl<T: Clone> SceneSnaps<T> {
    fn get_or_make(
        &mut self,
        src_addr: usize,
        size: [u32; 2],
        format: i32,
        make: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        if let Some(e) = self.entries.iter().find(|e| e.src_addr == src_addr && e.size == size && e.format == format) {
            return Some(e.texture.clone());
        }
        self.entries.retain(|e| e.src_addr != src_addr);
        let tex = make()?;
        while self.entries.len() >= 4 {
            self.entries.remove(0);
        }
        self.entries.push(SceneSnap { src_addr, size, format, texture: tex.clone() });
        Some(tex)
    }
}

static SCENE_SNAPS: Mutex<SceneSnaps<ID3D12Resource>> = Mutex::new(SceneSnaps::new());

/// Mutually exclusive per-generation accounting buckets for the 60 s `INFO` report:
/// every frame entering FG increments exactly one bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GenBucket {
    Drawn,
    NoLayer,
    NoHudless,
    HudlessMismatch,
    PlanesOver,
    Failure,
    Disabled,
}

// Once-a-minute INFO counters for Pass 1/Pass 2 capture, pairing, and disjoint FG buckets.
static UI_COUNTS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
const UI_CAPTURED: usize = 0;
const UI_REPLAYED: usize = 1;
const UI_STALE_REPLAY: usize = 2;
const UI_SKIP_CAP: usize = 3;
const UI_SKIP_REP: usize = 4;
const UI_BUSY: usize = 5;
const UI_SKIPPED_GEN: usize = 6;
const UI_GEN_DRAWN: usize = 7;
const UI_GEN_NO_LAYER: usize = 8;
const UI_GEN_NO_HUDLESS: usize = 9;
const UI_GEN_HUDLESS_MISMATCH: usize = 10;
const UI_GEN_PLANES_OVER: usize = 11;
const UI_GEN_FAILURE: usize = 12;
const UI_GEN_DISABLED: usize = 13;

pub(crate) fn note_gen_bucket(bucket: GenBucket) {
    let idx = match bucket {
        GenBucket::Drawn => UI_GEN_DRAWN,
        GenBucket::NoLayer => UI_GEN_NO_LAYER,
        GenBucket::NoHudless => UI_GEN_NO_HUDLESS,
        GenBucket::HudlessMismatch => UI_GEN_HUDLESS_MISMATCH,
        GenBucket::PlanesOver => UI_GEN_PLANES_OVER,
        GenBucket::Failure => UI_GEN_FAILURE,
        GenBucket::Disabled => UI_GEN_DISABLED,
    };
    UI_COUNTS[idx].fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn note_gen_skipped() {
    UI_COUNTS[UI_SKIPPED_GEN].fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn note_hdr_replay_skip() {
    UI_COUNTS[UI_SKIP_REP].fetch_add(1, Ordering::Relaxed);
}

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
static SHOWN: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReserveErr { AllocFailed, Busy }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmitOutcome { Missing, SdrPromoted, HdrPaired, HdrStaleDiscarded }

struct PendingSnap<U> {
    id: u64,
    src_addr: usize,
    ui: Option<U>,
}

struct FreshSnap<U> {
    src_addr: usize,
    ui: Option<U>,
}

/// A HUD-less snapshot (SDR copy or HDR Pass 2 replay) tracked from record -> submit -> present.
struct HudEntry<T, U> {
    id: u64,
    /// Presented backbuffer host address.
    target: usize,
    /// For HDR Pass 2 replays: the linear scene address (`Table s0+16`) whose Pass 1 snapshot
    /// must be fresh at submission time; `None` for SDR copies.
    hdr_src: Option<usize>,
    texture: Arc<T>,
    ui: Option<U>,
}

/// Single-mutex capture/replay/present state machine (submission-order pairing).
struct HudState<T, U = ()> {
    next_snap_id: u64,
    next_hud_id: u64,
    pending_snaps: Vec<PendingSnap<U>>,
    fresh_snaps: Vec<FreshSnap<U>>,
    pool: ArcPool<T>,
    hud_pending: Vec<HudEntry<T, U>>,
    hud_submitted: Vec<HudEntry<T, U>>,
}

static HUD_STATE: Mutex<HudState<ID3D12Resource, UiLayer>> = Mutex::new(HudState::new());

/// The scissor rects of the hero composite's draws into each presented
/// texture ([`hero_scissor`]), drained by [`take_bars`] at its present.
static BARS: Mutex<Vec<(usize, RECT)>> = Mutex::new(Vec::new());

thread_local! {
    /// [`take_bars`]' and [`complement_into`]'s scratch, reused across
    /// presents: the drained scissors and the complement's two work
    /// buffers — no allocation per frame once warmed.
    static BARS_SCRATCH: RefCell<Vec<RECT>> = const { RefCell::new(Vec::new()) };
    static BARS_FREE: RefCell<Vec<RECT>> = const { RefCell::new(Vec::new()) };
    static BARS_NEXT: RefCell<Vec<RECT>> = const { RefCell::new(Vec::new()) };
}

// Since the last line about it (every ten seconds): copies recorded,
// presents tagged with one, presents with frame generation on that had
// none, composite draws, those after a copy in their list, draws of other
// pipelines into a presented texture, copies with no free texture; the
// hero composite's draws whose scissor was kept, and the presents that
// repaint bars on generated frames.
static HUD_COUNTS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const HUD_COPIES: usize = 0;
const HUD_TAGGED: usize = 1;
const HUD_MISSING: usize = 2;
const HUD_COMPOSITES: usize = 3;
const HUD_AGAIN: usize = 4;
const HUD_OTHERS: usize = 5;
const HUD_BUSY: usize = 6;
const HUD_BAR_DRAWS: usize = 7;
const HUD_BAR_FRAMES: usize = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the card's time in the copy [`before_target_draw`] records goes
/// under (`crate::cardzones`): the draw behind it takes a mark of its own.
pub(crate) const CARD_COPY: &str =
    "layer: frame generation's copy of the colour without the interface";

impl<T, U> HudState<T, U> {
    const fn new() -> Self {
        Self {
            next_snap_id: 0,
            next_hud_id: 0,
            pending_snaps: Vec::new(),
            fresh_snaps: Vec::new(),
            pool: ArcPool::new(),
            hud_pending: Vec::new(),
            hud_submitted: Vec::new(),
        }
    }

    fn record_snap(&mut self, src_addr: usize, ui: Option<U>) -> u64 {
        self.next_snap_id += 1;
        let id = self.next_snap_id;
        self.pending_snaps.retain(|s| id.saturating_sub(s.id) < 16);
        self.pending_snaps.push(PendingSnap { id, src_addr, ui });
        id
    }

    fn submit_snap(&mut self, id: u64) {
        let Some(pos) = self.pending_snaps.iter().position(|s| s.id == id) else { return };
        let snap = self.pending_snaps.remove(pos);
        if let Some(existing) = self.fresh_snaps.iter_mut().find(|f| f.src_addr == snap.src_addr) {
            existing.ui = snap.ui;
        } else {
            while self.fresh_snaps.len() >= 8 {
                self.fresh_snaps.remove(0);
            }
            self.fresh_snaps.push(FreshSnap { src_addr: snap.src_addr, ui: snap.ui });
        }
    }

    fn cancel_snap(&mut self, id: u64) {
        self.pending_snaps.retain(|s| s.id != id);
    }

    fn reserve_hud(
        &mut self,
        target: usize,
        size: [u32; 2],
        format: i32,
        render_target: bool,
        hdr_src: Option<usize>,
        make: impl FnOnce() -> Option<T>,
    ) -> Result<(u64, Arc<T>), ReserveErr> {
        let id = self.next_hud_id + 1;
        self.hud_pending.retain(|c| id.saturating_sub(c.id) < 16);
        let texture = self.pool.acquire(size, format, render_target, make)?;
        self.next_hud_id = id;
        self.hud_pending.push(HudEntry {
            id,
            target,
            hdr_src,
            texture: texture.clone(),
            ui: None,
        });
        Ok((id, texture))
    }

    fn submit_hud(&mut self, id: u64) -> SubmitOutcome {
        let Some(pos) = self.hud_pending.iter().position(|c| c.id == id) else {
            return SubmitOutcome::Missing;
        };
        let mut entry = self.hud_pending.remove(pos);
        let outcome = if let Some(src_addr) = entry.hdr_src {
            let Some(fpos) = self.fresh_snaps.iter().position(|f| f.src_addr == src_addr) else {
                // No Pass 1 executed for `src_addr` ahead of this Pass 2: discard so a
                // stale scene snapshot is never presented to frame generation.
                return SubmitOutcome::HdrStaleDiscarded;
            };
            entry.ui = self.fresh_snaps.remove(fpos).ui;
            SubmitOutcome::HdrPaired
        } else {
            SubmitOutcome::SdrPromoted
        };
        while self.hud_submitted.len() >= 8 {
            self.hud_submitted.remove(0);
        }
        self.hud_submitted.push(entry);
        outcome
    }

    fn cancel_hud(&mut self, id: u64) {
        self.hud_pending.retain(|c| c.id != id);
    }

    fn present(&mut self, shown_addr: usize) -> Option<(Arc<T>, Option<U>)>
    where
        U: Clone,
    {
        // Drain any matching entries for `shown_addr`, keeping the newest one (the
        // pixels actually in `shown_addr` right now). Entries for other backbuffers
        // and `fresh_snaps` (pipelined Frame N+1 Pass 1) remain untouched.
        let mut matched = None;
        self.hud_submitted.retain(|c| {
            if c.target == shown_addr {
                matched = Some((c.texture.clone(), c.ui.clone()));
                false
            } else {
                true
            }
        });
        matched
    }
}

struct HudGuard<'a, T, U = ()> {
    state: &'a Mutex<HudState<T, U>>,
    id: u64,
    texture: Arc<T>,
    committed: bool,
}
impl<T, U> HudGuard<'_, T, U> {
    fn commit(mut self) -> u64 {
        self.committed = true;
        self.id
    }
}
impl<T, U> Drop for HudGuard<'_, T, U> {
    fn drop(&mut self) {
        if !self.committed {
            lock(self.state).cancel_hud(self.id);
        }
    }
}

pub(crate) struct HdrReplay {
    guard: Option<HudGuard<'static, ID3D12Resource, UiLayer>>,
    pub(crate) scene: ID3D12Resource,
    pub(crate) output: Arc<ID3D12Resource>,
}
impl HdrReplay {
    fn commit(mut self) -> u64 {
        self.guard.take().unwrap().commit()
    }
}

pub(crate) fn patch_hdr_table_words(table_words: &[u32], reach: usize, null_slot: u32, scene_srv_slot: u32) -> Vec<u32> {
    let min_len = reach.max(HDR_SCENE_TABLE_INDEX + 1);
    let mut words = Vec::with_capacity(table_words.len().max(min_len));
    words.extend_from_slice(table_words);
    if words.len() < min_len { words.resize(min_len, null_slot); }
    words[HDR_SCENE_TABLE_INDEX] = scene_srv_slot;
    words
}

/// Before a draw of `pipeline` into `target` alone (no depth), with frame
/// generation: if `target` is a texture the title presents ([`SHOWN`]) and
/// the draw is the title's hero composite ([`HERO_COMPOSITE`]), its
/// scissor is kept for the present ([`take_bars`]); if it is the title's
/// HDR interface composite ([`HDR_INTERFACE_COMPOSITE`]), the clean linear
/// HDR scene is captured before the UI blit; if it is the SDR interface
/// composite ([`INTERFACE_COMPOSITE`]; `triangle`: one triangle, one
/// instance), the target as it is now, the frame without the interface, is
/// copied into a texture of ours, recorded into `list` in front of the draw.
pub(crate) fn before_target_draw(
    list: &HostList,
    target: This,
    pipeline: &HostPipeline,
    triangle: bool,
    scissors: &[RECT],
    ui_source: Option<UiSource>,
) {
    if pipeline.hudless == PipelineKind::HdrInterfaceComposite {
        capture_hdr_scene(list, target, pipeline, ui_source);
        return;
    }
    let Some(texture) = crate::resource::host_resource(target) else {
        return;
    };
    let shown = texture.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown) {
        return;
    }
    if HERO_COMPOSITE
        .iter()
        .all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash))
    {
        hero_scissor(shown, scissors);
    }
    if pipeline.hudless == PipelineKind::HdrDisplayOutput && triangle { return; }
    let composite = triangle && pipeline.hudless == PipelineKind::SdrInterfaceComposite;
    if !composite {
        HUD_COUNTS[HUD_OTHERS].fetch_add(1, Ordering::Relaxed);
        static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let key = std::ptr::from_ref(pipeline) as usize;
        let mut seen = lock(&SEEN);
        if !seen.contains(&key) && seen.len() < 24 {
            seen.push(key);
            let hashes: Vec<&str> = pipeline.stages.iter().map(|s| s.shader.hash.as_str()).collect();
            tracing::info!(
                pipeline = %pipeline.name,
                state = %pipeline.state,
                triangle,
                hashes = ?hashes,
                after_the_copy_in_its_list = list.hudless() != 0,
                "frame generation: this pipeline draws into the texture the title presents (the scene's \
                 composite does; an interface drawn here before the interface composite would be in the \
                 colour without the interface)"
            );
        }
        return;
    }
    HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return;
    }
    // The target's host copy and the layout it is in at this point of the
    // list's recording: the copy's barriers bracket from and back to it.
    let Some(host_texture) = crate::resource::host_copy(target) else { return };
    let Some(layout) = list.layout_now(&host_texture) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "frame generation: the presented texture has more than one subresource; no colour without \
                 the interface is copied for it (said once)"
            );
        }
        return;
    };
    let guard = match hudless_reserve(texture, shown, false, None) {
        Ok(g) => g,
        Err(ReserveErr::Busy) => { HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed); return; }
        Err(_) => return,
    };
    let copy = guard.texture.clone();
    crate::cardzones::own(list, CARD_COPY);
    // To a layout that holds the copy's read, the copy, back to the layout
    // the draw's own preparation finds it in.
    let [to, back] = crate::barriers::around(texture, crate::barriers::WHOLE, layout, crate::barriers::ACCESS_COPY_SOURCE);
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
    // SAFETY: an open list; the source is in a copy-source layout in it,
    // ours is a copy's destination; same size, one level, formats of one
    // family.
    unsafe { list.list.CopyResource(&*copy, texture) };
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(&*copy);
    list.hold(Box::new(copy));
    // The host copy outlives the title's release of its resource until the
    // list has run.
    list.hold(Box::new(host_texture));
    list.mark_hudless(guard.commit());
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Ordering::Relaxed);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        // SAFETY: a live texture.
        let desc = unsafe { texture.GetDesc() };
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            pipeline = %pipeline.name,
            state = %pipeline.state,
            "frame generation: the colour without the interface is copied in front of the title's \
             interface composite (first time)"
        );
    }
}

fn scene_snapshot(src_addr: usize, desc: &D3D12_RESOURCE_DESC) -> Option<ID3D12Resource> {
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.DepthOrArraySize != 1
        || desc.SampleDesc.Count != 1
    {
        return None;
    }
    let size = [desc.Width as u32, desc.Height];
    lock(&SCENE_SNAPS).get_or_make(src_addr, size, desc.Format.0, || {
        let mut ours = *desc;
        (ours.MipLevels, ours.Flags, ours.Alignment) = (1, D3D12_RESOURCE_FLAG_NONE, 0);
        crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)
    })
}

fn capture_hdr_scene(list: &HostList, target: This, pipeline: &HostPipeline, ui_source: Option<UiSource>) {
    if list.hdr_scene() != 0 {
        UI_COUNTS[UI_SKIP_CAP].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let (Some(texture), Some(host_texture)) = (crate::resource::host_resource(target), crate::resource::host_copy(target)) else {
        UI_COUNTS[UI_SKIP_CAP].fetch_add(1, Ordering::Relaxed);
        return;
    };
    if host_texture.rest().is_some() {
        UI_COUNTS[UI_SKIP_CAP].fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    let src_addr = texture.as_raw() as usize;
    let Some(snap) = scene_snapshot(src_addr, &desc) else {
        UI_COUNTS[UI_SKIP_CAP].fetch_add(1, Ordering::Relaxed);
        return;
    };
    let whole = desc.MipLevels == 1;
    let sub = if whole { crate::barriers::WHOLE } else { [0, 0, 0, 0, 0, 0] };
    crate::cardzones::own(list, CARD_COPY);
    let [to, back] = crate::barriers::around(texture, sub, crate::barriers::LAYOUT_RENDER_TARGET, crate::barriers::ACCESS_COPY_SOURCE);
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
    let sub0 = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(r.clone())), Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    // SAFETY: an open list; `snap` rests in `PIXEL_SHADER_RESOURCE` and returns there after the copy.
    // The `PIXEL_SHADER_RESOURCE -> COPY_DEST` barrier ensures any prior frame's Pass 2 read of
    // `snap` on `queues[GRAPHICS]` completes before this frame's Pass 1 overwrites it.
    unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(&snap, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
        if whole { list.list.CopyResource(&snap, texture); } else {
            let (dst_loc, src_loc) = (sub0(&snap), sub0(texture));
            list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            let _ = (std::mem::ManuallyDrop::into_inner(dst_loc.pResource), std::mem::ManuallyDrop::into_inner(src_loc.pResource));
        }
        list.list.ResourceBarrier(&[crate::host::transition(&snap, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
    }
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(&snap);
    list.hold(Box::new(host_texture));
    let ui = if ui_layer_wanted() { capture_hdr_ui(list, ui_source, pipeline) } else { None };
    let snap_id = lock(&HUD_STATE).record_snap(src_addr, ui);
    list.mark_hdr_scene(snap_id);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::info!(
            width = desc.Width, height = desc.Height, format = desc.Format.0, mips = desc.MipLevels, pipeline = %pipeline.name,
            "frame generation: clean HDR linear scene copied in front of UI composite (first time)"
        );
    }
}

/// Captures Pass 1's (`HDR_INTERFACE_COMPOSITE`) exact interface texture (`Table s0+8`,
/// premultiplied RGBA8) into a GPU-idle slot of `UI_POOL`. Because Pass 1 is about to
/// sample it as an SRV, `crate::barriers` has already upgraded its shader-resource layout
/// to `LAYOUT_GENERIC_READ` with `ACCESS_COPY_SOURCE`, so no barrier on the title texture
/// is required (mirroring `dlssfg::dispatched`).
fn capture_hdr_ui(list: &HostList, ui_source: Option<UiSource>, pipeline: &HostPipeline) -> Option<UiLayer> {
    let Some((ui_host, srv_format, mapping)) = ui_source else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                slot = HDR_UI_TABLE_SLOT,
                index = HDR_UI_TABLE_INDEX,
                pipeline = %pipeline.name,
                "frame generation: HDR interface composite has no texture SRV at Table s0+8; falling back (said once)"
            );
        }
        return None;
    };
    if ui_host.rest().is_some() {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                pipeline = %pipeline.name,
                "frame generation: HDR interface layer is not enhanced-barrier managed; skipping exact UI capture (said once)"
            );
        }
        return None;
    }
    // SAFETY: a live texture.
    let desc = unsafe { ui_host.texture.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.DepthOrArraySize != 1 || desc.SampleDesc.Count != 1 {
        return None;
    }
    let size = [desc.Width as u32, desc.Height];
    let copy = match lock(&UI_POOL).acquire(size, desc.Format.0, false, || {
        let mut ours = desc;
        (ours.MipLevels, ours.Flags, ours.Alignment) = (1, D3D12_RESOURCE_FLAG_NONE, 0);
        crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)
    }) {
        Ok(c) => c,
        Err(ReserveErr::Busy) => {
            UI_COUNTS[UI_BUSY].fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Err(ReserveErr::AllocFailed) => return None,
    };
    let sub0 = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(r.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    // SAFETY: an open list; `ui_host.texture` is in a shader-resource layout (which holds
    // `ACCESS_COPY_SOURCE` via `crate::barriers`), and `copy` rests in
    // `NON_PIXEL_SHADER_RESOURCE` and returns there right after the copy.
    unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(
            &copy,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        if desc.MipLevels == 1 {
            list.list.CopyResource(&*copy, &ui_host.texture);
        } else {
            let (dst_loc, src_loc) = (sub0(&copy), sub0(&ui_host.texture));
            list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            let _ = (
                std::mem::ManuallyDrop::into_inner(dst_loc.pResource),
                std::mem::ManuallyDrop::into_inner(src_loc.pResource),
            );
        }
        list.list.ResourceBarrier(&[crate::host::transition(
            &copy,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        )]);
    }
    list.keep(&*copy);
    list.hold(Box::new(copy.clone()));
    list.hold(Box::new(ui_host));
    UI_COUNTS[UI_CAPTURED].fetch_add(1, Ordering::Relaxed);
    let view_format = srv_format.unwrap_or(desc.Format);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            srv_format = view_format.0,
            mips = desc.MipLevels,
            pipeline = %pipeline.name,
            "frame generation: exact HDR interface layer captured from Pass 1 Table s0+8 (first time)"
        );
    }
    Some(UiLayer { texture: copy, size, format: view_format, mapping })
}

pub(crate) fn begin_hdr_replay(
    list: &HostList,
    target: This,
    src_addr: usize,
    src_desc: &D3D12_RESOURCE_DESC,
) -> Option<HdrReplay> {
    let shown_tex = crate::resource::host_resource(target)?;
    let shown = shown_tex.as_raw() as usize;
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let scene = scene_snapshot(src_addr, src_desc)?;
    match hudless_reserve(shown_tex, shown, true, Some(src_addr)) {
        Ok(guard) => {
            HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
            let output = guard.texture.clone();
            Some(HdrReplay { guard: Some(guard), scene, output })
        }
        Err(ReserveErr::Busy) => {
            HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
            HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed);
            UI_COUNTS[UI_BUSY].fetch_add(1, Ordering::Relaxed);
            None
        }
        Err(ReserveErr::AllocFailed) => {
            HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

pub(crate) fn finish_hdr_replay(list: &HostList, replay: HdrReplay, pipeline: &HostPipeline) {
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        // SAFETY: live textures.
        let (out_desc, scene_desc) = unsafe { (replay.output.GetDesc(), replay.scene.GetDesc()) };
        tracing::info!(
            width = out_desc.Width, height = out_desc.Height, format = out_desc.Format.0, scene_format = scene_desc.Format.0, pipeline = %pipeline.name,
            "frame generation: HDR10 hudless frame rendered via display-output replay (first time)"
        );
    }
    let id = replay.commit();
    list.mark_hudless(id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Ordering::Relaxed);
}

/// Before a draw of the hero composite ([`HERO_COMPOSITE`]) into presented
/// texture `shown` (its address): its scissor, under which a cinematic's
/// aspect leaves the bars unwritten, is kept for the present
/// ([`take_bars`]). Recorded at record time, while the hudless copy is
/// tagged at submit time ([`submitted`]): a list recorded for the next
/// use of the same backbuffer before this present drains the scissor one
/// present early — at worst one frame of missing or extra bars.
fn hero_scissor(shown: usize, scissors: &[RECT]) {
    if scissors.is_empty() {
        return;
    }
    let mut bars = lock(&BARS);
    let mut added = false;
    for sc in scissors {
        let r = RECT {
            left: sc.left.max(0),
            top: sc.top.max(0),
            right: sc.right,
            bottom: sc.bottom,
        };
        if r.left >= r.right || r.top >= r.bottom {
            continue;
        }
        if bars.iter().any(|(t, s)| *t == shown && *s == r) {
            continue;
        }
        bars.push((shown, r));
        added = true;
    }
    if added {
        HUD_COUNTS[HUD_BAR_DRAWS].fetch_add(1, Ordering::Relaxed);
        // A frame's worth of draws; entries of textures never presented
        // again are let go with the oldest.
        if bars.len() > 128 {
            let n = bars.len() - 128;
            bars.drain(..n);
        }
    }
}

/// The rectangles of presented texture `shown` (its address; `size` its
/// width and height) the hero composite's scissor left unwritten since
/// its last present — a cinematic's bars, which stay the clear colour on
/// the title's picture — for the frames generated from it to repaint,
/// written into `out` (kept by the caller across presents: no allocation
/// per frame). The recorded scissors are drained; empty where they
/// covered the whole texture (no bars).
pub(crate) fn take_bars(shown: usize, size: [u32; 2], out: &mut Vec<RECT>) {
    out.clear();
    let any = BARS_SCRATCH.with(|scissors| {
        let mut scissors = scissors.borrow_mut();
        scissors.clear();
        {
            let mut bars = lock(&BARS);
            let sc = &mut *scissors;
            bars.retain(|(t, r)| {
                if *t == shown {
                    sc.push(*r);
                    false
                } else {
                    true
                }
            });
        }
        if scissors.is_empty() {
            return false;
        }
        complement_into(&scissors, size, out);
        !out.is_empty()
    });
    if any {
        HUD_COUNTS[HUD_BAR_FRAMES].fetch_add(1, Ordering::Relaxed);
    }
}

/// What of `size` ([width, height]) the `scissors` do not cover, as
/// rectangles: the bars, into `out`. The scissors' union is taken out of
/// the whole texture, rectangle by rectangle, on two scratch buffers
/// reused across calls; past a bound the answer is none (a scissor set
/// that is not a few rectangles is not a cinematic's).
fn complement_into(scissors: &[RECT], size: [u32; 2], out: &mut Vec<RECT>) {
    out.clear();
    let whole = RECT {
        left: 0,
        top: 0,
        right: size[0] as i32,
        bottom: size[1] as i32,
    };
    let capped = BARS_FREE.with(|free| {
        BARS_NEXT.with(|next| {
            let mut free = free.borrow_mut();
            let mut next = next.borrow_mut();
            free.clear();
            free.push(whole);
            for sc in scissors {
                let cut = RECT {
                    left: sc.left.clamp(whole.left, whole.right),
                    top: sc.top.clamp(whole.top, whole.bottom),
                    right: sc.right.clamp(whole.left, whole.right),
                    bottom: sc.bottom.clamp(whole.top, whole.bottom),
                };
                if cut.left >= cut.right || cut.top >= cut.bottom {
                    continue;
                }
                next.clear();
                next.reserve(free.len() + 3);
                for r in free.drain(..) {
                    if cut.right <= r.left
                        || cut.left >= r.right
                        || cut.bottom <= r.top
                        || cut.top >= r.bottom
                    {
                        next.push(r);
                        continue;
                    }
                    let xl = r.left.max(cut.left);
                    let xr = r.right.min(cut.right);
                    let yt = r.top.max(cut.top);
                    let yb = r.bottom.min(cut.bottom);
                    // What of `r` the cut does not cover: the full-height strips
                    // beside it, and the strips above and below it between them.
                    if cut.left > r.left {
                        next.push(RECT {
                            left: r.left,
                            top: r.top,
                            right: xl,
                            bottom: r.bottom,
                        });
                    }
                    if cut.right < r.right {
                        next.push(RECT {
                            left: xr,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                        });
                    }
                    if yt > r.top {
                        next.push(RECT {
                            left: xl,
                            top: r.top,
                            right: xr,
                            bottom: yt,
                        });
                    }
                    if yb < r.bottom {
                        next.push(RECT {
                            left: xl,
                            top: yb,
                            right: xr,
                            bottom: r.bottom,
                        });
                    }
                }
                if next.len() > 256 {
                    return true;
                }
                std::mem::swap(&mut *free, &mut *next);
            }
            free.retain(|r| r.left < r.right && r.top < r.bottom);
            out.extend_from_slice(&free);
            false
        })
    });
    if capped {
        out.clear();
    }
}

/// [`complement_into`] collecting into a fresh `Vec`: the tests' form.
#[cfg(test)]
fn complement(scissors: &[RECT], size: [u32; 2]) -> Vec<RECT> {
    let mut out = Vec::new();
    complement_into(scissors, size, &mut out);
    out
}

/// Acquires a GPU-idle snapshot texture (`Arc::strong_count == 1`, lazily allocated up to
/// [`POOL_MAX`]) matching `target` in the swap chain's format, resting in `COPY_DEST`.
fn hudless_reserve(
    target: &ID3D12Resource,
    shown: usize,
    render_target: bool,
    hdr_src: Option<usize>,
) -> Result<HudGuard<'static, ID3D12Resource, UiLayer>, ReserveErr> {
    // SAFETY: a live texture.
    let desc = unsafe { target.GetDesc() };
    let plain = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1;
    let format = crate::host::swap_format(desc.Format).filter(|_| plain);
    let Some(format) = format else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                format = desc.Format.0,
                levels = desc.MipLevels,
                samples = desc.SampleDesc.Count,
                "frame generation: the presented texture cannot be copied for the colour without the \
                 interface; none is tagged (said once)"
            );
        }
        return Err(ReserveErr::AllocFailed);
    };
    let size = [desc.Width as u32, desc.Height];
    let (id, texture) = lock(&HUD_STATE).reserve_hud(shown, size, format.0, render_target, hdr_src, || {
        let mut ours = desc;
        ours.Format = format;
        ours.Flags = if render_target { D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET } else { D3D12_RESOURCE_FLAG_NONE };
        ours.Alignment = 0;
        crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_DEST)
    })?;
    Ok(HudGuard { state: &HUD_STATE, id, texture, committed: false })
}

/// A host list that recorded copy/replay `id` of the colour without the interface
/// is submitted (in submission order, strictly after `submitted_hdr_scene` for the same list).
pub(crate) fn submitted(id: u64) {
    if id == 0 {
        return;
    }
    match lock(&HUD_STATE).submit_hud(id) {
        SubmitOutcome::HdrPaired => {
            UI_COUNTS[UI_REPLAYED].fetch_add(1, Ordering::Relaxed);
        }
        SubmitOutcome::HdrStaleDiscarded => {
            UI_COUNTS[UI_STALE_REPLAY].fetch_add(1, Ordering::Relaxed);
        }
        SubmitOutcome::SdrPromoted | SubmitOutcome::Missing => {}
    }
}

pub(crate) fn submitted_hdr_scene(id: u64) {
    if id != 0 {
        lock(&HUD_STATE).submit_snap(id);
    }
}

pub(crate) fn cancel_hudless(id: u64) {
    if id != 0 {
        lock(&HUD_STATE).cancel_hud(id);
    }
}

pub(crate) fn cancel_hdr_scene(id: u64) {
    if id != 0 {
        lock(&HUD_STATE).cancel_snap(id);
    }
}

/// At a present of host texture `shown`: it is one the title presents
/// ([`SHOWN`]), and the newest copy/replay of it submitted since its last
/// present, if any, is the frame's colour without the interface (together with
/// the paired Pass 1 [`UiLayer`], if captured). Called for every present, frame
/// generation or not: a copy is never left for a later frame's present to take.
pub(crate) fn presented(shown: &ID3D12Resource) -> (Option<Arc<ID3D12Resource>>, Option<UiLayer>) {
    let shown_addr = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown_addr) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Ordering::Relaxed) as usize % SHOWN.len()].store(shown_addr, Ordering::Relaxed);
    }
    let (first, ui_layer) = match lock(&HUD_STATE).present(shown_addr) {
        Some((h, u)) => (Some(h), u),
        None => (None, None),
    };
    if first.is_some() {
        HUD_COUNTS[HUD_TAGGED].fetch_add(1, Ordering::Relaxed);
    } else if wanted() {
        HUD_COUNTS[HUD_MISSING].fetch_add(1, Ordering::Relaxed);
    }
    let now = std::time::Instant::now();
    // Every ten seconds (debug): where the hudless copies stand.
    static REPORT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut report = lock(&REPORT);
    if report.is_none_or(|last| now.duration_since(last) >= std::time::Duration::from_secs(10)) {
        *report = Some(now);
        drop(report);
        let take = |n: usize| HUD_COUNTS[n].swap(0, Ordering::Relaxed);
        tracing::debug!(
            copies = take(HUD_COPIES),
            tagged = take(HUD_TAGGED),
            missing = take(HUD_MISSING),
            composites = take(HUD_COMPOSITES),
            again = take(HUD_AGAIN),
            others = take(HUD_OTHERS),
            busy = take(HUD_BUSY),
            bar_draws = take(HUD_BAR_DRAWS),
            bar_frames = take(HUD_BAR_FRAMES),
            "frame generation: hudless copies, last ten seconds"
        );
    } else {
        drop(report);
    }
    // Every 60 seconds (info): Pass 1/Pass 2 coverage and disjoint per-generation buckets.
    if wanted() {
        static UI_REPORT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
        let mut ui_report = lock(&UI_REPORT);
        match *ui_report {
            None => {
                *ui_report = Some(now);
            }
            Some(last) if now.duration_since(last) >= std::time::Duration::from_secs(60) => {
                *ui_report = Some(now);
                drop(ui_report);
                let take = |n: usize| UI_COUNTS[n].swap(0, Ordering::Relaxed);
                let captured = take(UI_CAPTURED);
                let replayed = take(UI_REPLAYED);
                let stale_replay = take(UI_STALE_REPLAY);
                let skip_cap = take(UI_SKIP_CAP);
                let skip_rep = take(UI_SKIP_REP);
                let busy = take(UI_BUSY);
                let skipped_gen = take(UI_SKIPPED_GEN);
                let drawn = take(UI_GEN_DRAWN);
                let no_layer = take(UI_GEN_NO_LAYER);
                let no_hudless = take(UI_GEN_NO_HUDLESS);
                let hudless_mismatch = take(UI_GEN_HUDLESS_MISMATCH);
                let planes_over = take(UI_GEN_PLANES_OVER);
                let failure = take(UI_GEN_FAILURE);
                let disabled = take(UI_GEN_DISABLED);
                let total_gen = drawn + no_layer + no_hudless + hudless_mismatch + planes_over + failure + disabled;
                if captured != 0 || replayed != 0 || stale_replay != 0 || total_gen != 0 || busy != 0 {
                    tracing::info!(
                        captured,
                        replayed,
                        stale_replay,
                        skip_cap,
                        skip_rep,
                        busy,
                        total_gen,
                        drawn,
                        no_layer,
                        no_hudless,
                        hudless_mismatch,
                        planes_over,
                        failure,
                        disabled,
                        skipped_gen,
                        "frame generation: interface layers, last 60 seconds"
                    );
                }
            }
            Some(_) => {}
        }
    }
    (first, ui_layer)
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use super::*;

    const SIZE: [u32; 2] = [3840, 2160];

    #[test]
    fn classifies_sdr_and_hdr_pipelines_and_patches_table_words() {
        for (pair, kind) in [
            (INTERFACE_COMPOSITE, PipelineKind::SdrInterfaceComposite),
            (HDR_INTERFACE_COMPOSITE, PipelineKind::HdrInterfaceComposite),
            (HDR_DISPLAY_OUTPUT, PipelineKind::HdrDisplayOutput),
        ] {
            assert_eq!(classify_hashes(pair), kind);
            assert_eq!(classify_hashes([pair[1], pair[0]]), kind);
        }
        assert_eq!(classify_hashes([HDR_INTERFACE_COMPOSITE[0]]), PipelineKind::Other);
        assert_eq!(classify_hashes([HDR_INTERFACE_COMPOSITE[0], HDR_DISPLAY_OUTPUT[1]]), PipelineKind::Other);
        assert_eq!(patch_hdr_table_words(&[100, 101, 102, 103, 104], 5, 999, 777), vec![100, 101, 777, 103, 104]);
        assert_eq!(patch_hdr_table_words(&[100], 5, 999, 777), vec![100, 999, 777, 999, 999]);
    }

    #[test]
    fn ui_layer_mode_env_parsing() {
        assert_eq!(parse_ui_layer_mode(None), Ok(UiLayerMode::Auto));
        assert_eq!(parse_ui_layer_mode(Some("")), Ok(UiLayerMode::Auto));
        assert_eq!(parse_ui_layer_mode(Some(" AUTO ")), Ok(UiLayerMode::Auto));
        for v in ["1", "on", "ON", "true", "yes"] {
            assert_eq!(parse_ui_layer_mode(Some(v)), Ok(UiLayerMode::On), "{v}");
        }
        for v in ["0", "off", "FALSE", "no"] {
            assert_eq!(parse_ui_layer_mode(Some(v)), Ok(UiLayerMode::Off), "{v}");
        }
        assert_eq!(parse_ui_layer_mode(Some("bogus")), Err(()));
    }

    #[test]
    fn arc_pool_refcount_reuse_cap_and_format_reset() {
        let mut pool: ArcPool<usize> = ArcPool::new();
        let mut next_id = 0usize;
        let mut make = || {
            let id = next_id;
            next_id += 1;
            Some(id)
        };
        // Acquire up to cap while all slots remain in-flight (held by caller).
        let mut held: Vec<Arc<usize>> = (0..POOL_MAX)
            .map(|_| pool.acquire(SIZE, 28, false, &mut make).expect("slot"))
            .collect();
        assert_eq!(pool.acquire(SIZE, 28, false, &mut make), Err(ReserveErr::Busy));
        // Drop one in-flight clone -> strong_count returns to 1 -> reused without new allocation.
        let freed_id = *held.remove(2);
        let reused = pool
            .acquire(SIZE, 28, false, || panic!("must reuse idle slot"))
            .expect("reused");
        assert_eq!(*reused, freed_id);
        // Upgrading to render_target resets the pool without invalidating in-flight Arcs.
        let rt_slot = pool.acquire(SIZE, 28, true, &mut make).expect("rt upgrade");
        assert_ne!(*rt_slot, freed_id);
        // Changing size resets the pool without invalidating in-flight Arcs.
        let resized = pool.acquire([1920, 1080], 28, true, &mut make).expect("resized");
        assert_ne!(*resized, *rt_slot);
        assert_eq!(held.len(), POOL_MAX - 1);
    }

    #[test]
    fn scene_snaps_reuses_per_source_and_caps_at_four() {
        let mut snaps: SceneSnaps<usize> = SceneSnaps::new();
        let mut next = 10usize;
        let mut make = || {
            let v = next;
            next += 1;
            Some(v)
        };
        let a = snaps.get_or_make(0x1000, SIZE, 26, &mut make).unwrap();
        assert_eq!(snaps.get_or_make(0x1000, SIZE, 26, || panic!("must reuse")).unwrap(), a);
        // Format/size change for same src_addr replaces the entry cleanly.
        let a2 = snaps.get_or_make(0x1000, [1920, 1080], 26, &mut make).unwrap();
        assert_ne!(a2, a);
        assert_eq!(snaps.entries.len(), 1);
        for i in 1..=5 {
            snaps.get_or_make(0x1000 + i, SIZE, 26, &mut make).unwrap();
        }
        assert_eq!(snaps.entries.len(), 4);
    }

    #[test]
    fn hdr_out_of_order_recording_pass2_before_pass1_pairs_at_submit() {
        let mut state: HudState<usize, u32> = HudState::new();
        let mut next = 100usize;
        let mut make = || {
            let v = next;
            next += 1;
            Some(v)
        };
        // Worker C records Pass 2 (`HDR_DISPLAY_OUTPUT`) BEFORE Worker B records Pass 1 (`HDR_INTERFACE_COMPOSITE`).
        let (hud_id, hud_tex) = state.reserve_hud(0x9000, SIZE, 24, true, Some(0xD55D), &mut make).unwrap();
        // Worker B records Pass 1 afterwards with its exact UI layer `42`.
        let snap_id = state.record_snap(0xD55D, Some(42));
        // On submission (GPU execution order on `queues[GRAPHICS]`), List_Pass1 submits before List_Pass2.
        state.submit_snap(snap_id);
        assert_eq!(state.submit_hud(hud_id), SubmitOutcome::HdrPaired);
        let (got_tex, got_ui) = state.present(0x9000).expect("paired hudless + ui");
        assert_eq!(*got_tex, *hud_tex);
        assert_eq!(got_ui, Some(42));
    }

    #[test]
    fn hdr_pipelined_next_frame_pass1_survives_current_present() {
        let mut state: HudState<usize, u32> = HudState::new();
        let mut next = 1usize;
        let mut make = || {
            let v = next;
            next += 1;
            Some(v)
        };
        // Frame N records & submits Pass 1 + Pass 2 targeting backbuffer A.
        let s_n = state.record_snap(0xD55D, Some(10));
        let (h_n, tex_n) = state.reserve_hud(0xA000, SIZE, 24, true, Some(0xD55D), &mut make).unwrap();
        state.submit_snap(s_n);
        assert_eq!(state.submit_hud(h_n), SubmitOutcome::HdrPaired);

        // Frame N+1 submits its Pass 1 BEFORE Frame N calls present() (pipelining across backbuffers A & B).
        let s_n1 = state.record_snap(0xD55D, Some(11));
        state.submit_snap(s_n1);

        // Frame N presents backbuffer A: must return Frame N's `(tex_n, Some(10))` and NOT wipe `fresh_snaps`!
        let (got_n, ui_n) = state.present(0xA000).expect("frame N");
        assert_eq!(*got_n, *tex_n);
        assert_eq!(ui_n, Some(10));
        drop(got_n);

        // Frame N+1 records & submits Pass 2 targeting backbuffer B -> pairs with Frame N+1's UI `11`!
        let (h_n1, tex_n1) = state.reserve_hud(0xB000, SIZE, 24, true, Some(0xD55D), &mut make).unwrap();
        assert_eq!(state.submit_hud(h_n1), SubmitOutcome::HdrPaired);
        let (got_n1, ui_n1) = state.present(0xB000).expect("frame N+1");
        assert_eq!(*got_n1, *tex_n1);
        assert_eq!(ui_n1, Some(11));
    }

    #[test]
    fn hdr_pass2_without_pass1_is_discarded_as_stale() {
        let mut state: HudState<usize, u32> = HudState::new();
        let mut next = 1usize;
        let mut make = || {
            let v = next;
            next += 1;
            Some(v)
        };
        // Frame 1 paired cleanly and consumed `fresh_snaps[0xD55D]`.
        let s1 = state.record_snap(0xD55D, Some(7));
        let (h1, _) = state.reserve_hud(0xA000, SIZE, 24, true, Some(0xD55D), &mut make).unwrap();
        state.submit_snap(s1);
        assert_eq!(state.submit_hud(h1), SubmitOutcome::HdrPaired);
        assert!(state.present(0xA000).is_some());

        // Frame 2 runs Pass 2 WITHOUT Pass 1 -> MUST NOT reuse Frame 1's scene snapshot!
        let (h2, _) = state.reserve_hud(0xB000, SIZE, 24, true, Some(0xD55D), &mut make).unwrap();
        assert_eq!(state.submit_hud(h2), SubmitOutcome::HdrStaleDiscarded);
        assert!(state.present(0xB000).is_none());
    }

    #[test]
    fn hdr_same_list_submit_order_cancel_rollback_and_multi_backbuffer_present() {
        let state: Mutex<HudState<usize, u32>> = Mutex::new(HudState::new());
        let next = std::sync::atomic::AtomicUsize::new(1);
        let make = || Some(next.fetch_add(1, Ordering::Relaxed));

        // Uncommitted HudGuard cancels on drop and frees its pool slot immediately.
        {
            let (id, tex) = lock(&state).reserve_hud(0x9000, SIZE, 24, true, Some(0x1000), make).unwrap();
            let guard = HudGuard { state: &state, id, texture: tex, committed: false };
            assert_eq!(lock(&state).hud_pending.len(), 1);
            drop(guard);
        }
        assert!(lock(&state).hud_pending.is_empty());

        // Same-list Pass 1 + Pass 2: `submit_snap` then `submit_hud` pairs cleanly, and
        // `present(A)` leaves backbuffer `B` untouched.
        let s_a = lock(&state).record_snap(0x1000, Some(100));
        let (h_a, tex_a) = lock(&state).reserve_hud(0xA000, SIZE, 24, true, Some(0x1000), make).unwrap();
        lock(&state).submit_snap(s_a);
        assert_eq!(lock(&state).submit_hud(h_a), SubmitOutcome::HdrPaired);

        let s_b = lock(&state).record_snap(0x1000, Some(200));
        let (h_b, tex_b) = lock(&state).reserve_hud(0xB000, SIZE, 24, true, Some(0x1000), make).unwrap();
        lock(&state).submit_snap(s_b);
        assert_eq!(lock(&state).submit_hud(h_b), SubmitOutcome::HdrPaired);

        let (pa, uia) = lock(&state).present(0xA000).unwrap();
        assert_eq!((*pa, uia), (*tex_a, Some(100)));
        let (pb, uib) = lock(&state).present(0xB000).unwrap();
        assert_eq!((*pb, uib), (*tex_b, Some(200)));

        // Cancel a pending snap so it never marks `fresh_snaps`.
        let s_c = lock(&state).record_snap(0x2000, Some(300));
        lock(&state).cancel_snap(s_c);
        lock(&state).submit_snap(s_c);
        let (h_c, _) = lock(&state).reserve_hud(0xC000, SIZE, 24, true, Some(0x2000), make).unwrap();
        assert_eq!(lock(&state).submit_hud(h_c), SubmitOutcome::HdrStaleDiscarded);
    }

    #[test]
    fn concurrent_hud_state_out_of_order_workers() {
        let state: Mutex<HudState<usize, u32>> = Mutex::new(HudState::new());
        let barrier = Barrier::new(2);
        let next = std::sync::atomic::AtomicUsize::new(1);
        for frame in 0..128u32 {
            let target = if frame % 2 == 0 { 0xA000 } else { 0xB000 };
            let (snap_id, hud_id, hud_tex) = std::thread::scope(|s| {
                let b1 = s.spawn(|| {
                    barrier.wait();
                    lock(&state).record_snap(0xD55D, Some(frame))
                });
                let b2 = s.spawn(|| {
                    barrier.wait();
                    lock(&state)
                        .reserve_hud(target, SIZE, 24, true, Some(0xD55D), || {
                            Some(next.fetch_add(1, Ordering::Relaxed))
                        })
                        .unwrap()
                });
                let sid = b1.join().unwrap();
                let (hid, htex) = b2.join().unwrap();
                (sid, hid, htex)
            });
            lock(&state).submit_snap(snap_id);
            assert_eq!(lock(&state).submit_hud(hud_id), SubmitOutcome::HdrPaired);
            let (got_tex, got_ui) = lock(&state).present(target).expect("paired");
            assert_eq!(*got_tex, *hud_tex);
            assert_eq!(got_ui, Some(frame));
        }
        assert!(lock(&state).hud_pending.is_empty());
        assert!(lock(&state).hud_submitted.is_empty());
    }
}

#[cfg(test)]
mod bars_tests {
    use super::*;

    fn assert_complement_matches_grid(scissors: &[RECT], size: [u32; 2]) {
        let out = complement(scissors, size);
        let (w, h) = (size[0] as usize, size[1] as usize);
        for r in &out {
            assert!(
                r.left >= 0
                    && r.top >= 0
                    && r.right <= size[0] as i32
                    && r.bottom <= size[1] as i32,
                "out-of-bounds rect {r:?} for size {size:?}"
            );
            assert!(r.left < r.right && r.top < r.bottom, "empty rect {r:?}");
        }
        for i in 0..out.len() {
            for j in (i + 1)..out.len() {
                let (a, b) = (&out[i], &out[j]);
                let disjoint = a.right <= b.left
                    || b.right <= a.left
                    || a.bottom <= b.top
                    || b.bottom <= a.top;
                assert!(disjoint, "overlapping output rects: {a:?} and {b:?}");
            }
        }
        let mut expected_covered = vec![false; w * h];
        for sc in scissors {
            let x0 = sc.left.clamp(0, size[0] as i32) as usize;
            let x1 = sc.right.clamp(0, size[0] as i32) as usize;
            let y0 = sc.top.clamp(0, size[1] as i32) as usize;
            let y1 = sc.bottom.clamp(0, size[1] as i32) as usize;
            if x0 < x1 && y0 < y1 {
                for y in y0..y1 {
                    expected_covered[y * w + x0..y * w + x1].fill(true);
                }
            }
        }
        let mut actual_uncovered = vec![0u8; w * h];
        for r in &out {
            for y in r.top as usize..r.bottom as usize {
                for x in r.left as usize..r.right as usize {
                    actual_uncovered[y * w + x] += 1;
                }
            }
        }
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                let want = u8::from(!expected_covered[idx]);
                assert_eq!(
                    actual_uncovered[idx], want,
                    "pixel ({x}, {y}) mismatch for scissors {scissors:?} size {size:?}"
                );
            }
        }
    }

    #[test]
    fn complement_finds_cinematic_bars_and_ignores_full_scissor() {
        let full = [RECT {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        }];
        assert!(complement(&full, [3840, 2160]).is_empty());

        let letterbox = [RECT {
            left: 0,
            top: 104,
            right: 3840,
            bottom: 2056,
        }];
        assert_eq!(
            complement(&letterbox, [3840, 2160]),
            vec![
                RECT {
                    left: 0,
                    top: 0,
                    right: 3840,
                    bottom: 104
                },
                RECT {
                    left: 0,
                    top: 2056,
                    right: 3840,
                    bottom: 2160
                },
            ]
        );
    }

    #[test]
    fn complement_matches_reference_grid_across_overlapping_adjacent_clipped_and_cap() {
        // Overlapping scissors.
        assert_complement_matches_grid(
            &[
                RECT {
                    left: 2,
                    top: 3,
                    right: 12,
                    bottom: 11,
                },
                RECT {
                    left: 7,
                    top: 6,
                    right: 17,
                    bottom: 14,
                },
                RECT {
                    left: 9,
                    top: 1,
                    right: 14,
                    bottom: 15,
                },
            ],
            [20, 16],
        );

        // Adjacent scissors (horizontally, vertically, and full-cover quadrant tiling).
        assert_complement_matches_grid(
            &[
                RECT {
                    left: 0,
                    top: 2,
                    right: 10,
                    bottom: 10,
                },
                RECT {
                    left: 10,
                    top: 2,
                    right: 20,
                    bottom: 10,
                },
            ],
            [20, 12],
        );
        assert_complement_matches_grid(
            &[
                RECT {
                    left: 3,
                    top: 0,
                    right: 17,
                    bottom: 6,
                },
                RECT {
                    left: 3,
                    top: 6,
                    right: 17,
                    bottom: 12,
                },
            ],
            [20, 12],
        );
        let tiled = complement(
            &[
                RECT {
                    left: 0,
                    top: 0,
                    right: 10,
                    bottom: 6,
                },
                RECT {
                    left: 10,
                    top: 0,
                    right: 20,
                    bottom: 6,
                },
                RECT {
                    left: 0,
                    top: 6,
                    right: 10,
                    bottom: 12,
                },
                RECT {
                    left: 10,
                    top: 6,
                    right: 20,
                    bottom: 12,
                },
            ],
            [20, 12],
        );
        assert!(tiled.is_empty());

        // Full-target and oversized full-target scissors leave empty complement.
        assert!(
            complement(
                &[RECT {
                    left: 0,
                    top: 0,
                    right: 20,
                    bottom: 12
                }],
                [20, 12]
            )
            .is_empty()
        );
        assert!(
            complement(
                &[RECT {
                    left: -5,
                    top: -3,
                    right: 25,
                    bottom: 15
                }],
                [20, 12]
            )
            .is_empty()
        );

        // Clipped, out-of-bounds, and degenerate scissors.
        assert_complement_matches_grid(
            &[
                RECT {
                    left: -4,
                    top: -2,
                    right: 8,
                    bottom: 6,
                },
                RECT {
                    left: 14,
                    top: 8,
                    right: 28,
                    bottom: 20,
                },
                RECT {
                    left: -10,
                    top: 0,
                    right: -1,
                    bottom: 12,
                },
                RECT {
                    left: 20,
                    top: 0,
                    right: 30,
                    bottom: 12,
                },
                RECT {
                    left: 9,
                    top: 4,
                    right: 4,
                    bottom: 10,
                },
                RECT {
                    left: 5,
                    top: 7,
                    right: 5,
                    bottom: 11,
                },
            ],
            [20, 12],
        );
        assert!(
            complement(
                &[RECT {
                    left: 0,
                    top: 0,
                    right: 16,
                    bottom: 16
                }],
                [0, 16]
            )
            .is_empty()
        );
        assert!(
            complement(
                &[RECT {
                    left: 0,
                    top: 0,
                    right: 16,
                    bottom: 16
                }],
                [16, 0]
            )
            .is_empty()
        );

        // Deterministic property sweep over small 24x16 grids.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_i32 = |lo: i32, hi: i32| -> i32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let span = (hi - lo + 1) as u64;
            lo + (seed % span) as i32
        };
        for _ in 0..120 {
            let count = next_i32(0, 7) as usize;
            let scissors: Vec<RECT> = (0..count)
                .map(|_| RECT {
                    left: next_i32(-4, 26),
                    top: next_i32(-4, 18),
                    right: next_i32(-2, 28),
                    bottom: next_i32(-2, 20),
                })
                .collect();
            assert_complement_matches_grid(&scissors, [24, 16]);
        }

        // >256 rectangles cap: 85 diagonal 1x1 holes yield 1 + 3*85 = 256 rects (uncapped),
        // while 86 holes reach 259 > 256 and return empty.
        let mut holes = Vec::with_capacity(86);
        for k in 0..85 {
            let p = 2 * k + 1;
            holes.push(RECT {
                left: p,
                top: p,
                right: p + 1,
                bottom: p + 1,
            });
        }
        let at_cap = complement(&holes, [256, 256]);
        assert_eq!(at_cap.len(), 256);
        assert_complement_matches_grid(&holes, [256, 256]);

        holes.push(RECT {
            left: 171,
            top: 171,
            right: 172,
            bottom: 172,
        });
        assert!(complement(&holes, [256, 256]).is_empty());
        // Cap triggers mid-loop even if a trailing scissor covers the whole target.
        holes.push(RECT {
            left: 0,
            top: 0,
            right: 256,
            bottom: 256,
        });
        assert!(complement(&holes, [256, 256]).is_empty());
    }

    #[test]
    fn hero_scissor_and_take_bars_drain_per_target() {
        let target_a = 0x1111_0001usize;
        let target_b = 0x2222_0002usize;
        hero_scissor(
            target_a,
            &[RECT {
                left: 0,
                top: 24,
                right: 1280,
                bottom: 696,
            }],
        );
        hero_scissor(
            target_b,
            &[RECT {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 720,
            }],
        );

        let mut bars = Vec::new();
        take_bars(target_a, [1280, 720], &mut bars);
        assert_eq!(
            bars,
            vec![
                RECT {
                    left: 0,
                    top: 0,
                    right: 1280,
                    bottom: 24
                },
                RECT {
                    left: 0,
                    top: 696,
                    right: 1280,
                    bottom: 720
                },
            ]
        );
        // Drained on first take_bars.
        take_bars(target_a, [1280, 720], &mut bars);
        assert!(bars.is_empty());
        take_bars(target_b, [1280, 720], &mut bars);
        assert!(bars.is_empty());
    }

    #[test]
    fn take_bars_drains_stored_scissors_on_first_call_and_returns_empty_on_second() {
        let target_a = 0x3333_0001usize;
        let target_b = 0x3333_0002usize;

        hero_scissor(
            target_a,
            &[
                RECT {
                    left: -10,
                    top: 100,
                    right: 960,
                    bottom: 980,
                },
                RECT {
                    left: 960,
                    top: 100,
                    right: 2000,
                    bottom: 980,
                },
                RECT {
                    left: 50,
                    top: 50,
                    right: 50,
                    bottom: 100,
                },
            ],
        );
        hero_scissor(
            target_b,
            &[RECT {
                left: 100,
                top: 0,
                right: 1820,
                bottom: 1080,
            }],
        );

        let mut bars = Vec::new();
        take_bars(target_a, [1920, 1080], &mut bars);
        assert_eq!(
            bars,
            vec![
                RECT {
                    left: 960,
                    top: 0,
                    right: 1920,
                    bottom: 100
                },
                RECT {
                    left: 960,
                    top: 980,
                    right: 1920,
                    bottom: 1080
                },
                RECT {
                    left: 0,
                    top: 0,
                    right: 960,
                    bottom: 100
                },
                RECT {
                    left: 0,
                    top: 980,
                    right: 960,
                    bottom: 1080
                },
            ]
        );
        take_bars(target_a, [1920, 1080], &mut bars);
        assert!(bars.is_empty());

        // Sibling target remains intact until its own first take_bars call, then drains.
        take_bars(target_b, [1920, 1080], &mut bars);
        assert_eq!(
            bars,
            vec![
                RECT {
                    left: 0,
                    top: 0,
                    right: 100,
                    bottom: 1080
                },
                RECT {
                    left: 1820,
                    top: 0,
                    right: 1920,
                    bottom: 1080
                },
            ]
        );
        take_bars(target_b, [1920, 1080], &mut bars);
        assert!(bars.is_empty());
    }
}
