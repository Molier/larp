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
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, ID3D12Resource,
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

/// Maximum snapshots kept in `UI_POOL` (3–4 in normal pipelining; capped at 6).
const UI_POOL_MAX: usize = 6;

/// Lazy refcount-checked ring pool of UI-layer snapshots (`strong_count == 1` => GPU-idle).
struct UiPool<T> {
    size: [u32; 2],
    format: i32,
    slots: Vec<Arc<T>>,
    next: usize,
}

impl<T> UiPool<T> {
    const fn new() -> Self {
        Self { size: [0, 0], format: 0, slots: Vec::new(), next: 0 }
    }

    fn acquire(&mut self, size: [u32; 2], format: i32, make: impl FnOnce() -> Option<T>) -> Option<Arc<T>> {
        if self.size != size || self.format != format {
            self.slots.clear();
            self.size = size;
            self.format = format;
            self.next = 0;
        }
        let n = self.slots.len();
        for offset in 0..n {
            let idx = (self.next + offset) % n;
            if Arc::strong_count(&self.slots[idx]) == 1 {
                self.next = (idx + 1) % n;
                return Some(self.slots[idx].clone());
            }
        }
        if n >= UI_POOL_MAX {
            return None;
        }
        let tex = Arc::new(make()?);
        self.slots.push(tex.clone());
        self.next = 0;
        Some(tex)
    }
}

static UI_POOL: Mutex<UiPool<ID3D12Resource>> = Mutex::new(UiPool::new());

// Once-a-minute INFO counters for exact UI-layer compositing.
static UI_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const UI_CAPTURED: usize = 0;
const UI_DRAWN: usize = 1;
const UI_MISSING: usize = 2;
const UI_BUSY: usize = 3;

pub(crate) fn note_ui_layer_drawn() {
    UI_COUNTS[UI_DRAWN].fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn note_ui_layer_missing() {
    UI_COUNTS[UI_MISSING].fetch_add(1, Ordering::Relaxed);
}

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
static SHOWN: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReserveErr { Deduplicated, NoScene, AllocFailed, Busy }

/// A copy of a presented texture taken in front of the interface composite.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry<T, U = ()> {
    id: u64,
    /// The host texture copied (its address).
    target: usize,
    epoch: u64,
    slot: usize,
    lease: Option<u64>,
    texture: T,
    ui: Option<U>,
}

struct Leased<T, U = ()> { lease_id: u64, submitted: bool, cancelled: bool, entry: Entry<T, U> }

/// The textures the copies go to in turn (a present reads one while later
/// lists may already be recorded), with their size and format.
struct HudlessTextures<T> {
    epoch: u64,
    size: [u32; 2],
    format: i32,
    render_target: bool,
    textures: [T; 4],
}

/// Single-mutex ring state machine (`SCENE_RING` and `HUD_RING` are never held together).
struct Ring<T, U = ()> {
    next_id: u64, next_epoch: u64, next_lease: u64,
    pool: Option<HudlessTextures<T>>, pending: Vec<Entry<T, U>>, submitted: Vec<Entry<T, U>>, leased: Vec<Leased<T, U>>,
}

static HUD_RING: Mutex<Ring<ID3D12Resource, UiLayer>> = Mutex::new(Ring::new());
static SCENE_RING: Mutex<Ring<ID3D12Resource, UiLayer>> = Mutex::new(Ring::new());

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

impl<T, U> Ring<T, U> {
    const fn new() -> Self {
        Self { next_id: 0, next_epoch: 0, next_lease: 0, pool: None, pending: Vec::new(), submitted: Vec::new(), leased: Vec::new() }
    }
}

impl<T: Clone, U: Clone> Ring<T, U> {
    #[allow(clippy::too_many_arguments)]
    fn alloc(&mut self, target: usize, size: [u32; 2], format: i32, rt: bool, lease: Option<u64>, ui: Option<U>, evicted: &mut Vec<u64>, make: impl FnOnce() -> Option<[T; 4]>) -> Result<(u64, T), ReserveErr> {
        if self.pool.as_ref().is_none_or(|p| p.size != size || p.format != format || (rt && !p.render_target)) {
            self.next_epoch += 1;
            self.pool = Some(HudlessTextures { epoch: self.next_epoch, size, format, render_target: rt, textures: make().ok_or(ReserveErr::AllocFailed)? });
        }
        let id = self.next_id + 1;
        self.pending.retain(|c| (id.saturating_sub(c.id) < 16) || { if let Some(lid) = c.lease { evicted.push(lid); } false });
        let pool = self.pool.as_ref().unwrap();
        let busy = self.pending.iter().chain(&self.submitted).chain(self.leased.iter().map(|l| &l.entry))
            .fold(0u8, |m, c| if c.epoch == pool.epoch { m | (1 << c.slot) } else { m });
        let slot = (0..4).map(|i| (id as usize + i) % 4).find(|&s| busy & (1 << s) == 0).ok_or(ReserveErr::Busy)?;
        self.next_id = id;
        let texture = pool.textures[slot].clone();
        self.pending.push(Entry { id, target, epoch: pool.epoch, slot, lease, texture: texture.clone(), ui });
        Ok((id, texture))
    }

    fn reserve_scene(ring: &Mutex<Self>, list_id: u64, target: usize, size: [u32; 2], format: i32, make: impl FnOnce() -> Option<[T; 4]>) -> Result<Guard<'_, T, U>, ReserveErr> {
        let mut r = lock(ring);
        if list_id != 0 || r.pending.iter().any(|c| c.target == target) || r.submitted.iter().any(|c| c.target == target) {
            return Err(ReserveErr::Deduplicated);
        }
        let (id, texture) = r.alloc(target, size, format, false, None, None, &mut Vec::new(), make)?;
        Ok(Guard { ring, id, texture, committed: false })
    }

    #[allow(clippy::too_many_arguments)]
    fn reserve_output<'a>(hud: &'a Mutex<Self>, scene: &Mutex<Self>, shown: usize, size: [u32; 2], format: i32, rt: bool, lease: Option<u64>, ui: Option<U>, make: impl FnOnce() -> Option<[T; 4]>) -> Result<Guard<'a, T, U>, ReserveErr> {
        let mut evicted = Vec::new();
        let res = lock(hud).alloc(shown, size, format, rt, lease, ui, &mut evicted, make);
        if !evicted.is_empty() { lock(scene).leased.retain(|l| !evicted.contains(&l.lease_id)); }
        let (id, texture) = res?;
        Ok(Guard { ring: hud, id, texture, committed: false })
    }

    fn begin_replay<'a>(scene_ring: &'a Mutex<Self>, list_id: u64, src_addr: usize, reserve_out: impl FnOnce(u64, Option<U>) -> Result<Guard<'a, T, U>, ReserveErr>) -> Result<ReplayGuard<'a, T, U>, ReserveErr> {
        let (lease_id, scene, ui, consumed_list) = lock(scene_ring).lease_scene(list_id, src_addr).ok_or(ReserveErr::NoScene)?;
        match reserve_out(lease_id, ui) {
            Ok(out) => { let output = out.texture.clone(); Ok(ReplayGuard { scene_ring, out: Some(out), lease_id, consumed_list, scene, output }) }
            Err(e) => { lock(scene_ring).restore_scene(lease_id); Err(e) }
        }
    }

    fn lease_scene(&mut self, list_id: u64, target: usize) -> Option<(u64, T, Option<U>, bool)> {
        let (entry, sub, same) = (list_id != 0)
            .then(|| self.pending.iter().position(|c| c.id == list_id && c.target == target).map(|i| (self.pending.remove(i), false, true)))
            .flatten()
            .or_else(|| self.submitted.iter().position(|c| c.target == target).map(|i| (self.submitted.remove(i), true, false)))
            .or_else(|| self.pending.iter().position(|c| c.target == target).map(|i| (self.pending.remove(i), false, false)))?;
        self.next_lease += 1;
        let lid = self.next_lease;
        self.leased.retain(|l| lid.saturating_sub(l.lease_id) < 16);
        let tex = entry.texture.clone();
        let ui = entry.ui.clone();
        self.leased.push(Leased { lease_id: lid, submitted: sub, cancelled: false, entry });
        Some((lid, tex, ui, same))
    }

    fn restore_scene(&mut self, lease_id: u64) {
        if let Some(l) = self.leased.iter().position(|l| l.lease_id == lease_id).map(|i| self.leased.remove(i)) && !l.cancelled {
            let dst = if l.submitted { &mut self.submitted } else { &mut self.pending };
            let pos = dst.partition_point(|c| c.id < l.entry.id);
            dst.insert(pos, l.entry);
            while self.submitted.len() > 8 { self.submitted.remove(0); }
        }
    }

    fn promote(&mut self, id: u64, evicted: &mut Vec<u64>) {
        if let Some(item) = self.pending.iter().position(|c| c.id == id).map(|i| self.pending.remove(i)) {
            while self.submitted.len() >= 8 { if let Some(lid) = self.submitted.remove(0).lease { evicted.push(lid); } }
            self.submitted.push(item);
        } else if let Some(l) = self.leased.iter_mut().find(|l| l.entry.id == id) { l.submitted = true; }
    }

    fn cancel(&mut self, id: u64) -> Option<u64> {
        if let Some(i) = self.pending.iter().position(|c| c.id == id) { return self.pending.remove(i).lease; }
        if let Some(l) = self.leased.iter_mut().find(|l| l.entry.id == id) { l.cancelled = true; }
        None
    }

    fn present(hud: &Mutex<Self>, scene: &Mutex<Self>, shown_addr: usize) -> Option<(T, Option<U>)> {
        let (mut first, mut retired) = (None, Vec::new());
        lock(hud).submitted.retain(|c| (c.target != shown_addr) || {
            if let Some(lid) = c.lease { retired.push(lid); }
            if first.is_none() { first = Some((c.texture.clone(), c.ui.clone())); }
            false
        });
        let mut sr = lock(scene);
        sr.submitted.clear();
        sr.leased.retain(|l| !retired.contains(&l.lease_id));
        first
    }
}

struct Guard<'a, T: Clone, U: Clone = ()> { ring: &'a Mutex<Ring<T, U>>, id: u64, texture: T, committed: bool }
impl<T: Clone, U: Clone> Guard<'_, T, U> {
    fn attach_ui(&mut self, ui: U) {
        if let Some(entry) = lock(self.ring).pending.iter_mut().find(|c| c.id == self.id) {
            entry.ui = Some(ui);
        }
    }
    fn commit(mut self) -> u64 { self.committed = true; self.id }
}
impl<T: Clone, U: Clone> Drop for Guard<'_, T, U> { fn drop(&mut self) { if !self.committed { let _ = lock(self.ring).cancel(self.id); } } }

pub(crate) struct ReplayGuard<'a, T: Clone, U: Clone = ()> {
    scene_ring: &'a Mutex<Ring<T, U>>, out: Option<Guard<'a, T, U>>, lease_id: u64, consumed_list: bool,
    pub(crate) scene: T, pub(crate) output: T,
}
pub(crate) type HdrReplay = ReplayGuard<'static, ID3D12Resource, UiLayer>;
impl<T: Clone, U: Clone> ReplayGuard<'_, T, U> { fn commit(mut self) -> (u64, bool) { (self.out.take().unwrap().commit(), self.consumed_list) } }
impl<T: Clone, U: Clone> Drop for ReplayGuard<'_, T, U> {
    fn drop(&mut self) { if let Some(out) = self.out.take() { drop(out); lock(self.scene_ring).restore_scene(self.lease_id); } }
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
    let guard = match hudless_reserve(texture, shown, false, None, None) {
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
    unsafe { list.list.CopyResource(&copy, texture) };
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(&copy);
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

fn capture_hdr_scene(list: &HostList, target: This, pipeline: &HostPipeline, ui_source: Option<UiSource>) {
    let (Some(texture), Some(host_texture)) = (crate::resource::host_resource(target), crate::resource::host_copy(target)) else { return };
    if host_texture.rest().is_some() { return; }
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.DepthOrArraySize != 1 || desc.SampleDesc.Count != 1 { return; }
    let mut guard = match Ring::reserve_scene(&SCENE_RING, list.hdr_scene(), texture.as_raw() as usize, [desc.Width as u32, desc.Height], desc.Format.0, || {
        let mut ours = desc;
        (ours.MipLevels, ours.Flags, ours.Alignment) = (1, D3D12_RESOURCE_FLAG_NONE, 0);
        (0..4).map(|_| crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)).collect::<Option<Vec<_>>>()?.try_into().ok()
    }) {
        Ok(g) => g,
        Err(ReserveErr::Busy) => { HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed); return; }
        Err(_) => return,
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
    // SAFETY: an open list; `guard.texture` rests in `PIXEL_SHADER_RESOURCE` and returns there after the copy.
    unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(&guard.texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
        if whole { list.list.CopyResource(&guard.texture, texture); } else {
            let (dst_loc, src_loc) = (sub0(&guard.texture), sub0(texture));
            list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            let _ = (std::mem::ManuallyDrop::into_inner(dst_loc.pResource), std::mem::ManuallyDrop::into_inner(src_loc.pResource));
        }
        list.list.ResourceBarrier(&[crate::host::transition(&guard.texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
    }
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(&guard.texture);
    list.hold(Box::new(host_texture));
    if ui_layer_wanted() && let Some(ui) = capture_hdr_ui(list, ui_source, pipeline) {
        guard.attach_ui(ui);
    }
    list.mark_hdr_scene(guard.commit());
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
    let copy = match lock(&UI_POOL).acquire(size, desc.Format.0, || {
        let mut ours = desc;
        (ours.MipLevels, ours.Flags, ours.Alignment) = (1, D3D12_RESOURCE_FLAG_NONE, 0);
        crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)
    }) {
        Some(c) => c,
        None => {
            UI_COUNTS[UI_BUSY].fetch_add(1, Ordering::Relaxed);
            return None;
        }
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

pub(crate) fn begin_hdr_replay(list: &HostList, target: This, src_addr: usize) -> Option<HdrReplay> {
    let shown_tex = crate::resource::host_resource(target)?;
    let shown = shown_tex.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown) { return None; }
    if list.hudless() != 0 { HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed); return None; }
    match Ring::begin_replay(&SCENE_RING, list.hdr_scene(), src_addr, |lid, ui| hudless_reserve(shown_tex, shown, true, Some(lid), ui)) {
        Ok(replay) => { HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed); Some(replay) }
        Err(ReserveErr::NoScene) => None,
        Err(e) => {
            HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
            if e == ReserveErr::Busy { HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed); }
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
    let (id, consumed_list) = replay.commit();
    if consumed_list { let _ = list.take_hdr_scene(); }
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

/// One of the four textures the colour without the interface is copied to
/// (the first of them, from `id` on, that no pending or submitted copy
/// still names), made like `target` in the swap chain's format; `None` if
/// `target` is no plain 2D texture of a format that is shown, or all four
/// are in use.
fn hudless_reserve(target: &ID3D12Resource, shown: usize, render_target: bool, lease: Option<u64>, ui: Option<UiLayer>) -> Result<Guard<'static, ID3D12Resource, UiLayer>, ReserveErr> {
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
    Ring::reserve_output(&HUD_RING, &SCENE_RING, shown, size, format.0, render_target, lease, ui, || {
        let mut ours = desc;
        ours.Format = format;
        ours.Flags = if render_target { D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET } else { D3D12_RESOURCE_FLAG_NONE };
        ours.Alignment = 0;
        let textures = (0..4)
            .map(|_| crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_DEST))
            .collect::<Option<Vec<_>>>()?;
        textures.try_into().ok()
    })
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted (in submission order, before the present that follows it).
pub(crate) fn submitted(id: u64) {
    if id == 0 {
        return;
    }
    let mut evicted = Vec::new();
    lock(&HUD_RING).promote(id, &mut evicted);
    if !evicted.is_empty() { lock(&SCENE_RING).leased.retain(|l| !evicted.contains(&l.lease_id)); }
}

pub(crate) fn submitted_hdr_scene(id: u64) { if id != 0 { lock(&SCENE_RING).promote(id, &mut Vec::new()); } }
pub(crate) fn cancel_hudless(id: u64) { if id != 0 && let Some(lid) = lock(&HUD_RING).cancel(id) { lock(&SCENE_RING).leased.retain(|l| l.lease_id != lid); } }
pub(crate) fn cancel_hdr_scene(id: u64) { if id != 0 { let _ = lock(&SCENE_RING).cancel(id); } }

/// At a present of host texture `shown`: it is one the title presents
/// ([`SHOWN`]), and the first copy of it submitted since its last present,
/// if any, is the frame's colour without the interface (together with the
/// paired Pass 1 [`UiLayer`], if captured). Called for every present, frame
/// generation or not: a copy is never left for a later frame's present to take.
pub(crate) fn presented(shown: &ID3D12Resource) -> (Option<ID3D12Resource>, Option<UiLayer>) {
    let shown_addr = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown_addr) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Ordering::Relaxed) as usize % SHOWN.len()].store(shown_addr, Ordering::Relaxed);
    }
    let (first, ui_layer) = match Ring::present(&HUD_RING, &SCENE_RING, shown_addr) {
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
    // Every 60 seconds (info): exact Pass 1 interface layer counters.
    if wanted() && ui_layer_wanted() {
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
                let (captured, drawn, missing, busy) = (
                    take(UI_CAPTURED),
                    take(UI_DRAWN),
                    take(UI_MISSING),
                    take(UI_BUSY),
                );
                if captured != 0 || drawn != 0 || missing != 0 || busy != 0 {
                    tracing::info!(
                        captured,
                        drawn,
                        missing,
                        busy,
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
    const SLOTS: [usize; 4] = [0, 1, 2, 3];

    fn scene(sr: &Mutex<Ring<usize>>, list_id: u64, tgt: usize) -> Result<Guard<'_, usize>, ReserveErr> { Ring::reserve_scene(sr, list_id, tgt, SIZE, 26, || Some(SLOTS)) }
    fn sdr<'a>(hr: &'a Mutex<Ring<usize>>, sr: &Mutex<Ring<usize>>, shown: usize) -> Result<Guard<'a, usize>, ReserveErr> { Ring::reserve_output(hr, sr, shown, SIZE, 28, false, None, None, || Some(SLOTS)) }
    fn replay<'a>(sr: &'a Mutex<Ring<usize>>, hr: &'a Mutex<Ring<usize>>, list_id: u64, src: usize, shown: usize) -> Result<ReplayGuard<'a, usize>, ReserveErr> {
        Ring::begin_replay(sr, list_id, src, |lid, ui| Ring::reserve_output(hr, sr, shown, SIZE, 24, true, Some(lid), ui, || Some(SLOTS)))
    }

    #[test]
    fn classifies_sdr_and_hdr_pipelines_and_patches_table_words() {
        for (pair, kind) in [(INTERFACE_COMPOSITE, PipelineKind::SdrInterfaceComposite), (HDR_INTERFACE_COMPOSITE, PipelineKind::HdrInterfaceComposite), (HDR_DISPLAY_OUTPUT, PipelineKind::HdrDisplayOutput)] {
            assert_eq!(classify_hashes(pair), kind);
            assert_eq!(classify_hashes([pair[1], pair[0]]), kind);
        }
        assert_eq!(classify_hashes([HDR_INTERFACE_COMPOSITE[0]]), PipelineKind::Other);
        assert_eq!(classify_hashes([HDR_INTERFACE_COMPOSITE[0], HDR_DISPLAY_OUTPUT[1]]), PipelineKind::Other);
        assert_eq!(patch_hdr_table_words(&[100, 101, 102, 103, 104], 5, 999, 777), vec![100, 101, 777, 103, 104]);
        assert_eq!(patch_hdr_table_words(&[100], 5, 999, 777), vec![100, 999, 777, 999, 999]);
    }

    #[test]
    fn hdr_scene_lifecycle_same_list_cross_list_pipelined_and_cancel() {
        let (sr, hr) = (Mutex::new(Ring::new()), Mutex::new(Ring::new()));
        let g1 = scene(&sr, 0, 0x1000).unwrap();
        let (s1_tex, s1_id) = (g1.texture, g1.commit());
        assert_eq!(scene(&sr, s1_id, 0x1000).err(), Some(ReserveErr::Deduplicated));
        let r1 = replay(&sr, &hr, s1_id, 0x1000, 0x9000).unwrap();
        assert_eq!(r1.scene, s1_tex);
        let g2 = scene(&sr, 0, 0x1000).unwrap();
        assert_ne!(g2.texture, s1_tex);
        let (h1_id, same) = r1.commit();
        assert!(same);
        lock(&hr).promote(h1_id, &mut Vec::new());
        assert_eq!(Ring::present(&hr, &sr, 0x9000), Some((1, None)));
        let _ = lock(&sr).cancel(g2.commit());
        assert!(lock(&sr).pending.is_empty());

        let g3 = scene(&sr, 0, 0x2000).unwrap();
        let (s3_tex, s3_id) = (g3.texture, g3.commit());
        let r3 = replay(&sr, &hr, 0, 0x2000, 0x9001).unwrap();
        lock(&sr).promote(s3_id, &mut Vec::new());
        drop(r3);
        assert_eq!(lock(&sr).submitted.len(), 1);
        let r3_retry = replay(&sr, &hr, 0, 0x2000, 0x9001).unwrap();
        assert_eq!(r3_retry.scene, s3_tex);
        if let Some(lid) = lock(&hr).cancel(r3_retry.commit().0) { lock(&sr).leased.retain(|l| l.lease_id != lid); }
        assert!(lock(&hr).pending.is_empty() && lock(&sr).leased.is_empty());
    }

    #[test]
    fn concurrent_scene_ring_barrier_reservation_and_exhaustion() {
        let (sr, barrier) = (Mutex::new(Ring::new()), Barrier::new(4));
        for _ in 0..128 {
            let (sr_ref, b_ref) = (&sr, &barrier);
            let slots: Vec<usize> = std::thread::scope(|s| {
                let hs: Vec<_> = (0..4).map(|t| s.spawn(move || {
                    b_ref.wait();
                    let g = scene(sr_ref, 0, 0x1000 + t).unwrap();
                    let slot = g.texture;
                    b_ref.wait();
                    if t == 0 { assert_eq!(scene(sr_ref, 0, 0x5000).err(), Some(ReserveErr::Busy)); }
                    b_ref.wait();
                    if t == 3 { drop(g); } else { let _ = lock(sr_ref).cancel(g.commit()); }
                    slot
                })).collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect()
            });
            assert_eq!(slots.into_iter().fold(0u8, |m, s| m | (1 << s)), 0b1111);
            assert!(lock(&sr).pending.is_empty());
        }
    }

    #[test]
    fn concurrent_target_dedup_barrier_race_and_rollback() {
        let (sr, barrier) = (Mutex::new(Ring::new()), Barrier::new(2));
        for round in 0..128usize {
            let (target, sr_ref, b_ref) = (0x7000 + round, &sr, &barrier);
            let res: Vec<Option<u64>> = std::thread::scope(|s| {
                let hs: Vec<_> = (0..2).map(|_| s.spawn(move || {
                    b_ref.wait();
                    let r = scene(sr_ref, 0, target);
                    b_ref.wait();
                    match r {
                        Ok(g) => {
                            assert_eq!(lock(sr_ref).pending.len(), 1);
                            if round % 2 == 0 { drop(g); Some(0) } else { Some(g.commit()) }
                        }
                        Err(e) => { assert_eq!(e, ReserveErr::Deduplicated); None }
                    }
                })).collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect()
            });
            assert_eq!(res.iter().filter(|r| r.is_some()).count(), 1);
            let winner = res.into_iter().flatten().next().unwrap();
            if winner == 0 { drop(scene(&sr, 0, target).unwrap()); } else {
                lock(&sr).promote(winner, &mut Vec::new());
                assert_eq!(scene(&sr, 0, target).err(), Some(ReserveErr::Deduplicated));
                lock(&sr).submitted.clear();
            }
        }
    }

    #[test]
    fn concurrent_hdr_replay_and_sdr_output_barrier_race_with_drop_rollback() {
        let (sr, hr, barrier) = (Mutex::new(Ring::new()), Mutex::new(Ring::new()), Barrier::new(2));
        for _ in 0..128 {
            for tgt in [0xA000, 0xB000] {
                let id = scene(&sr, 0, tgt).unwrap().commit();
                lock(&sr).promote(id, &mut Vec::new());
            }
            let (out0, out1, id1) = std::thread::scope(|s| {
                let h0 = s.spawn(|| { barrier.wait(); let r0 = replay(&sr, &hr, 0, 0xA000, 0xF000).unwrap(); let out = r0.output; barrier.wait(); assert_eq!(lock(&hr).pending.len(), 2); drop(r0); out });
                let h1 = s.spawn(|| { barrier.wait(); let r1 = replay(&sr, &hr, 0, 0xB000, 0xF001).unwrap(); let out = r1.output; barrier.wait(); (out, r1.commit().0) });
                let (o0, (o1, id1)) = (h0.join().unwrap(), h1.join().unwrap());
                (o0, o1, id1)
            });
            assert_ne!(out0, out1);
            assert_eq!(lock(&hr).pending.len(), 1);
            let retry = replay(&sr, &hr, 0, 0xA000, 0xF000).unwrap();
            assert_ne!(retry.output, out1);
            lock(&hr).promote(id1, &mut Vec::new());
            lock(&hr).promote(retry.commit().0, &mut Vec::new());
            assert_eq!(Ring::present(&hr, &sr, 0xF001), Some((out1, None)));
            assert!(Ring::present(&hr, &sr, 0xF000).is_some());

            let (sdr0, sdr1) = std::thread::scope(|s| {
                let a = s.spawn(|| { barrier.wait(); let g = sdr(&hr, &sr, 0xE000).unwrap(); let t = g.texture; barrier.wait(); drop(g); t });
                let b = s.spawn(|| { barrier.wait(); let g = sdr(&hr, &sr, 0xE001).unwrap(); let t = g.texture; barrier.wait(); let _ = lock(&hr).cancel(g.commit()); t });
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_ne!(sdr0, sdr1);
            assert!(lock(&hr).pending.is_empty() && lock(&sr).leased.is_empty());
        }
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
    fn ui_pool_refcount_reuse_cap_and_format_reset() {
        let mut pool: UiPool<usize> = UiPool::new();
        let mut next_id = 0usize;
        let mut make = || {
            let id = next_id;
            next_id += 1;
            Some(id)
        };
        // Acquire up to cap while all slots remain in-flight (held by caller).
        let mut held: Vec<Arc<usize>> = (0..UI_POOL_MAX)
            .map(|_| pool.acquire(SIZE, 28, &mut make).expect("slot"))
            .collect();
        assert!(pool.acquire(SIZE, 28, &mut make).is_none(), "capped while all in-flight");
        // Drop one in-flight clone -> strong_count returns to 1 -> reused without new allocation.
        let freed_id = *held.remove(2);
        let reused = pool.acquire(SIZE, 28, || panic!("must reuse idle slot")).expect("reused");
        assert_eq!(*reused, freed_id);
        // Changing format resets pool without invalidating existing in-flight Arcs.
        let fresh = pool.acquire([1920, 1080], 28, &mut make).expect("resized");
        assert_ne!(*fresh, freed_id);
        assert_eq!(held.len(), UI_POOL_MAX - 1);
    }

    #[test]
    fn hdr_ui_layer_pairs_with_scene_and_survives_rollback() {
        let (sr, hr): (Mutex<Ring<usize, usize>>, Mutex<Ring<usize, usize>>) =
            (Mutex::new(Ring::new()), Mutex::new(Ring::new()));
        let mut g = Ring::reserve_scene(&sr, 0, 0x3000, SIZE, 26, || Some(SLOTS)).unwrap();
        g.attach_ui(42);
        let s_id = g.commit();
        lock(&sr).promote(s_id, &mut Vec::new());

        // Rollback a failed replay -> paired UI layer is restored with the scene entry.
        let r_aborted = Ring::begin_replay(&sr, 0, 0x3000, |lid, ui| {
            assert_eq!(ui, Some(42));
            Ring::reserve_output(&hr, &sr, 0x9900, SIZE, 24, true, Some(lid), ui, || Some(SLOTS))
        })
        .unwrap();
        drop(r_aborted);

        // Retried replay carries the exact same paired UI layer to present().
        let r_ok = Ring::begin_replay(&sr, 0, 0x3000, |lid, ui| {
            Ring::reserve_output(&hr, &sr, 0x9900, SIZE, 24, true, Some(lid), ui, || Some(SLOTS))
        })
        .unwrap();
        let out_slot = r_ok.output;
        let (h_id, _) = r_ok.commit();
        lock(&hr).promote(h_id, &mut Vec::new());
        assert_eq!(Ring::present(&hr, &sr, 0x9900), Some((out_slot, Some(42))));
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
