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
//! Under HDR10 output the title draws no interface composite into the
//! presented texture; its HDR output pass is drawn a second time with the
//! interface layer cleared instead (the section "Under HDR output" below).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_RENDER_TARGET_VIEW_DESC, D3D12_RENDER_TARGET_VIEW_DESC_0,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RTV_DIMENSION_TEXTURE2D, D3D12_TEX2D_RTV, ID3D12Resource,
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

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
static SHOWN: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

/// A copy of a presented texture taken without the interface.
struct Copied<T> {
    id: u64,
    /// The host texture copied/presented (its raw address).
    target: usize,
    /// Raw pointer identity of the ring slot texture.
    key: usize,
    texture: T,
    /// For the HDR scene-snapshot path (`hdr2_begin`/`hdr2_end`), the
    /// `(title_scene_addr, pre_hud_key)` that must have been submitted by
    /// `before_scene_hud_draw` earlier in the same frame on the GPU
    /// submission stream. `None` for SDR composite / HDR separate-layer paths.
    scene_snap: Option<(usize, usize)>,
    /// Present frame number assigned at submission (`0` while still pending).
    frame: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SubmittedSnap {
    scene: usize,
    key: usize,
    frame: u64,
}

static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Number of HUDless textures in the ring (exceeds the 4–5 concurrent
/// in-flight submissions observed with late submission + present queue).
const HUD_RING: usize = 6;

/// A copy handed to frame generation, holding an `Arc` lease until the
/// generator's GPU work retires so its ring slot cannot be overwritten early.
#[derive(Clone)]
pub(crate) struct CopyLease<T = ID3D12Resource> {
    pub(crate) texture: T,
    _reading: Arc<()>,
}

pub(crate) type HudlessCopy = CopyLease<ID3D12Resource>;

struct HudlessSlot<T> {
    key: usize,
    texture: T,
    submitted_fence: u64,
    reading: Arc<()>,
}

/// The textures the copies go to in turn (a present reads one while later
/// lists may already be recorded), with their size and format.
struct HudlessTextures<T> {
    size: [u32; 2],
    format: i32,
    slots: [HudlessSlot<T>; HUD_RING],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcquireError {
    AllocFailed,
    RingBusy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitOutcome {
    None,
    Accepted,
    RejectedMissingSnap,
}

struct PresentOutcome<T> {
    lease: Option<CopyLease<T>>,
    mismatched: u64,
}

fn slot_busy(finished: u64, submitted_fence: u64, reading: &Arc<()>, in_queue: bool) -> bool {
    in_queue || Arc::strong_count(reading) > 1 || submitted_fence > finished
}

fn copy_spec(desc: &D3D12_RESOURCE_DESC) -> Option<([u32; 2], DXGI_FORMAT)> {
    let plain = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1;
    let format = crate::host::swap_format(desc.Format).filter(|_| plain)?;
    Some(([desc.Width as u32, desc.Height], format))
}

/// Ring, queue, and submission-correlation state for HUDless captures, kept
/// generic over the texture handle so ring exhaustion, GPU-read leases,
/// frame-number validation, and submission-order scene-snapshot correlation
/// can be unit-tested without a hardware D3D12 device.
struct HudlessRing<T> {
    pending: Vec<Copied<T>>,
    submitted: Vec<Copied<T>>,
    textures: Option<HudlessTextures<T>>,
    last_snap: Option<SubmittedSnap>,
}

impl<T> HudlessRing<T> {
    const fn new() -> Self {
        Self { pending: Vec::new(), submitted: Vec::new(), textures: None, last_snap: None }
    }
}

impl<T: Clone> HudlessRing<T> {
    fn acquire(
        &mut self,
        id: u64,
        target: usize,
        size: [u32; 2],
        format: i32,
        scene_snap: Option<(usize, usize)>,
        finished: u64,
        mut make_slot: impl FnMut() -> Option<(T, usize)>,
    ) -> Result<T, AcquireError> {
        if self.textures.as_ref().is_none_or(|t| t.size != size || t.format != format) {
            let mut slots = Vec::with_capacity(HUD_RING);
            for _ in 0..HUD_RING {
                let Some((texture, key)) = make_slot() else {
                    return Err(AcquireError::AllocFailed);
                };
                slots.push(HudlessSlot { key, texture, submitted_fence: 0, reading: Arc::new(()) });
            }
            let slots: [HudlessSlot<T>; HUD_RING] = slots.try_into().map_err(|_| AcquireError::AllocFailed)?;
            self.textures = Some(HudlessTextures { size, format, slots });
        }
        self.pending.retain(|c| id.saturating_sub(c.id) < 16);
        let slots = &self.textures.as_ref().ok_or(AcquireError::AllocFailed)?.slots;
        let busy = |s: &HudlessSlot<T>| {
            let in_queue = self.pending.iter().chain(self.submitted.iter()).any(|c| c.key == s.key);
            slot_busy(finished, s.submitted_fence, &s.reading, in_queue)
        };
        for i in 0..HUD_RING {
            let pick = (id as usize + i) % HUD_RING;
            if !busy(&slots[pick]) {
                let texture = slots[pick].texture.clone();
                self.pending.push(Copied {
                    id,
                    target,
                    key: slots[pick].key,
                    texture: texture.clone(),
                    scene_snap,
                    frame: 0,
                });
                return Ok(texture);
            }
        }
        Err(AcquireError::RingBusy)
    }

    fn discard(&mut self, id: u64) -> bool {
        if id == 0 {
            return false;
        }
        let Some(at) = self.pending.iter().position(|c| c.id == id) else {
            return false;
        };
        self.pending.swap_remove(at);
        true
    }

    fn submitted_scene_snap(&mut self, scene: usize, key: usize, frame: u64) {
        self.last_snap = Some(SubmittedSnap { scene, key, frame });
    }

    fn submitted(&mut self, id: u64, frame: u64, started_fence: u64) -> SubmitOutcome {
        if id == 0 {
            return SubmitOutcome::None;
        }
        let Some(at) = self.pending.iter().position(|c| c.id == id) else {
            return SubmitOutcome::None;
        };
        let mut copied = self.pending.swap_remove(at);
        let key = copied.key;
        // Mark the ring slot busy through this GPU submission even if we
        // reject handing it to FG below (the GPU list still writes it).
        if let Some(textures) = self.textures.as_mut() {
            for slot in &mut textures.slots {
                if slot.key == key {
                    slot.submitted_fence = slot.submitted_fence.max(started_fence);
                    break;
                }
            }
        }
        if let Some((req_scene, req_key)) = copied.scene_snap {
            let snap = self.last_snap.take();
            if snap != Some(SubmittedSnap { scene: req_scene, key: req_key, frame }) {
                return SubmitOutcome::RejectedMissingSnap;
            }
        }
        copied.frame = frame;
        while self.submitted.len() >= 8 {
            self.submitted.remove(0);
        }
        self.submitted.push(copied);
        SubmitOutcome::Accepted
    }

    fn presented(&mut self, shown: usize, frame: u64, started_fence: u64) -> PresentOutcome<T> {
        if self.last_snap.is_some_and(|s| s.frame <= frame) {
            self.last_snap = None;
        }
        let mut matched: Option<Copied<T>> = None;
        let mut mismatched: u64 = 0;
        let mut keep = Vec::with_capacity(self.submitted.len());
        for c in self.submitted.drain(..) {
            if c.target == shown && c.frame == frame {
                // Keep the newest submission for this target in this frame.
                matched = Some(c);
            } else if c.frame < frame {
                // Stale copy from an earlier frame: never hand to FG.
                mismatched += 1;
            } else if c.target == shown {
                // Future-frame copy on the same target: mismatch for this present.
                mismatched += 1;
                keep.push(c);
            } else {
                keep.push(c);
            }
        }
        self.submitted = keep;
        let lease = matched.map(|copy| {
            let mut reading = None;
            if let Some(textures) = self.textures.as_mut() {
                for slot in &mut textures.slots {
                    if slot.key == copy.key {
                        slot.submitted_fence = slot.submitted_fence.max(started_fence);
                        reading = Some(slot.reading.clone());
                        break;
                    }
                }
            }
            CopyLease { texture: copy.texture, _reading: reading.unwrap_or_else(|| Arc::new(())) }
        });
        PresentOutcome { lease, mismatched }
    }
}

static HUD_RING_STATE: Mutex<HudlessRing<ID3D12Resource>> = Mutex::new(HudlessRing::new());

// Since the last debug line (every ten seconds): copies recorded, presents
// tagged with one, presents with frame generation on that had none, composite
// draws, those after a copy in their list, draws of other pipelines into a
// presented texture, copies with no free texture.
static HUD_COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const HUD_COPIES: usize = 0;
const HUD_TAGGED: usize = 1;
const HUD_MISSING: usize = 2;
const HUD_COMPOSITES: usize = 3;
const HUD_AGAIN: usize = 4;
const HUD_OTHERS: usize = 5;
const HUD_BUSY: usize = 6;

// Since the last info line (every 60 seconds): tagged, missing, refused due to
// frame-number mismatch, refused at submit for missing same-frame scene
// snapshot, skipped because ring was busy, skipped for non-shader-read scene
// layout, discarded pending entries on list reset/drop.
static MIN_COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const MIN_TAGGED: usize = 0;
const MIN_MISSING: usize = 1;
const MIN_MISMATCHED_FRAME: usize = 2;
const MIN_SNAP_MISSING: usize = 3;
const MIN_RING_BUSY: usize = 4;
const MIN_BAD_LAYOUT: usize = 5;
const MIN_DISCARDED: usize = 6;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the card's time in the copy [`before_target_draw`] records goes
/// under (`crate::cardzones`): the draw behind it takes a mark of its own.
pub(crate) const CARD_COPY: &str =
    "layer: frame generation's copy of the colour without the interface";

/// Before a draw of `pipeline` into `target` alone (no depth), with frame
/// generation: if `target` is a texture the title presents and the draw is
/// the title's interface composite ([`INTERFACE_COMPOSITE`]; `triangle`:
/// one triangle, one instance), the target as it is now, the frame
/// without the interface, is copied into a texture of ours, recorded into
/// `list` in front of the draw; the present after the list's submission
/// takes it as the colour without the interface. One copy a list. Other
/// pipelines that draw into a presented texture are named in the log once
/// each with their shader hashes: the interface is in the copy if one of
/// them draws it before the composite, and the hashes say whether the
/// composite's are [`INTERFACE_COMPOSITE`]'s.
pub(crate) fn before_target_draw(list: &HostList, target: This, pipeline: &HostPipeline, triangle: bool) -> Seen {
    let Some(texture) = crate::resource::host_resource(target) else { return Seen::Not };
    let shown = texture.as_raw() as usize;
    let composite =
        triangle && INTERFACE_COMPOSITE.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash));
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown) {
        if composite && crate::hdr::active() {
            // Under HDR output the composite has not been seen drawing into a
            // presented texture: where it draws instead says where the
            // interface goes (said once).
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                // SAFETY: a live texture.
                let desc = unsafe { texture.GetDesc() };
                tracing::info!(
                    width = desc.Width,
                    height = desc.Height,
                    format = desc.Format.0,
                    flags = format_args!("{:#x}", desc.Flags.0),
                    resource = format_args!("{target:?}"),
                    "frame generation: under HDR output the title's interface composite draws into a texture it \
                     does not present (said once)"
                );
            }
        }
        return Seen::Not;
    }
    if !composite {
        let hdr_output = triangle
            && hdr_mode() != HdrMode::Off
            && crate::hdr::active()
            && HDR_OUTPUT.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash));
        HUD_COUNTS[HUD_OTHERS].fetch_add(1, Ordering::Relaxed);
        static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let key = std::ptr::from_ref(pipeline) as usize;
        let mut seen = lock(&SEEN);
        let first = !seen.contains(&key) && seen.len() < 24;
        if first {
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
        return Seen::Other { first, hdr_output };
    }
    HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return Seen::Composite;
    }
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    // The target's host copy and the layout it is in at this point of the
    // list's recording: the copy's barriers bracket from and back to it.
    let Some(host_texture) = crate::resource::host_copy(target) else { return Seen::Composite };
    let Some(layout) = list.layout_now(&host_texture) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "frame generation: the presented texture has more than one subresource; no colour without \
                 the interface is copied for it (said once)"
            );
        }
        return Seen::Composite;
    };
    let Some(copy) = hudless_texture(texture, shown, id, None) else { return Seen::Composite };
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
    list.mark_hudless(id);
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
    Seen::Composite
}

/// Acquires one of the [`HUD_RING`] textures for copy `id` targeting `shown`
/// (atomically pushing `Copied` into the pending queue so no concurrent
/// recording can claim the same slot). Returns `None` if `target` is no plain
/// 2D texture of a swap-chain format or all slots are still queued, in flight
/// on the GPU, or leased to frame generation.
fn hudless_texture(
    target: &ID3D12Resource,
    shown: usize,
    id: u64,
    scene_snap: Option<(usize, usize)>,
) -> Option<ID3D12Resource> {
    // SAFETY: a live texture.
    let desc = unsafe { target.GetDesc() };
    let Some((size, format)) = copy_spec(&desc) else {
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
        return None;
    };
    let mut ours = desc;
    ours.Format = format;
    // A target too: under HDR output the colour without the interface
    // is drawn into it ([`hdr_begin`]/[`hdr2_begin`]), not copied.
    ours.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ours.Alignment = 0;
    let finished = crate::host::finished();
    let mut ring = lock(&HUD_RING_STATE);
    match ring.acquire(id, shown, size, format.0, scene_snap, finished, || {
        let tex = crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let key = tex.as_raw() as usize;
        Some((tex, key))
    }) {
        Ok(tex) => Some(tex),
        Err(AcquireError::RingBusy) => {
            drop(ring);
            HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed);
            MIN_COUNTS[MIN_RING_BUSY].fetch_add(1, Ordering::Relaxed);
            None
        }
        Err(AcquireError::AllocFailed) => None,
    }
}

/// Discards a pending HUDless copy when its host list is reset or dropped
/// without being submitted, immediately freeing its ring slot.
pub(crate) fn discard(id: u64) {
    if id == 0 {
        return;
    }
    if lock(&HUD_RING_STATE).discard(id) {
        MIN_COUNTS[MIN_DISCARDED].fetch_add(1, Ordering::Relaxed);
    }
}

/// Records in GPU submission order that a host list executing
/// [`before_scene_hud_draw`] for `scene` into snapshot texture `snap_key`
/// was submitted during frame `frame`.
pub(crate) fn submitted_scene_snap(scene: usize, snap_key: usize, frame: u64) {
    lock(&HUD_RING_STATE).submitted_scene_snap(scene, snap_key, frame);
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted during frame `frame` as submission `started_fence` (in GPU
/// submission order, before the present that follows it).
pub(crate) fn submitted(id: u64, frame: u64, started_fence: u64) {
    if id == 0 {
        return;
    }
    if lock(&HUD_RING_STATE).submitted(id, frame, started_fence) == SubmitOutcome::RejectedMissingSnap {
        MIN_COUNTS[MIN_SNAP_MISSING].fetch_add(1, Ordering::Relaxed);
    }
}

/// At a present of host texture `shown` for present frame `frame`: registers
/// `shown` in [`SHOWN`], refuses any entry whose submitted frame tag does not
/// match `frame` (counting it), and returns a GPU-read lease on the newest
/// same-frame copy for `shown`, if any. Called for every present, frame
/// generation or not, so stale entries are never left for a later frame.
pub(crate) fn presented(shown: &ID3D12Resource, frame: u64) -> Option<HudlessCopy> {
    let shown_addr = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown_addr) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Ordering::Relaxed) as usize % SHOWN.len()].store(shown_addr, Ordering::Relaxed);
    }
    let started = crate::host::started();
    let PresentOutcome { lease, mismatched } = lock(&HUD_RING_STATE).presented(shown_addr, frame, started);
    if mismatched != 0 {
        MIN_COUNTS[MIN_MISMATCHED_FRAME].fetch_add(mismatched, Ordering::Relaxed);
    }
    if lease.is_some() {
        HUD_COUNTS[HUD_TAGGED].fetch_add(1, Ordering::Relaxed);
        MIN_COUNTS[MIN_TAGGED].fetch_add(1, Ordering::Relaxed);
    } else if wanted() {
        HUD_COUNTS[HUD_MISSING].fetch_add(1, Ordering::Relaxed);
        MIN_COUNTS[MIN_MISSING].fetch_add(1, Ordering::Relaxed);
    }
    let now = std::time::Instant::now();
    // Every ten seconds (debug): detailed copy counts.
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
            "frame generation: hudless copies, last ten seconds"
        );
    }
    // Every 60 seconds (info): frame-tag & synchronization health summary.
    static MINUTE: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut minute = lock(&MINUTE);
    if minute.is_none() {
        *minute = Some(now);
    } else if minute.is_some_and(|last| now.duration_since(last) >= std::time::Duration::from_secs(60)) {
        *minute = Some(now);
        drop(minute);
        let take = |n: usize| MIN_COUNTS[n].swap(0, Ordering::Relaxed);
        let tagged = take(MIN_TAGGED);
        let missing = take(MIN_MISSING);
        let mismatched_frame = take(MIN_MISMATCHED_FRAME);
        let snap_missing = take(MIN_SNAP_MISSING);
        let ring_busy = take(MIN_RING_BUSY);
        let bad_layout = take(MIN_BAD_LAYOUT);
        let discarded = take(MIN_DISCARDED);
        if tagged + missing + mismatched_frame + snap_missing + ring_busy + bad_layout + discarded > 0 {
            tracing::info!(
                tagged,
                missing,
                mismatched_frame,
                snap_missing,
                ring_busy,
                bad_layout,
                discarded,
                "frame generation: hudless capture, last 60 s"
            );
        }
    }
    lease
}

// ---------------------------------------------------------------------------
// Under HDR output.
//
// With HDR10 output the title never draws the interface composite
// ([`INTERFACE_COMPOSITE`]) into the texture it presents: the only draw seen
// there is one full-screen triangle with no blend, its HDR output pass
// ([`HDR_OUTPUT`]), which writes every pixel of the PQ picture and, by its
// inputs, takes the interface layer in with the scene. No copy is taken in
// front of it, and frame generation moved the interface with the scene's
// motion vectors (subtitles doubled above and below while driving).
//
// The colour without the interface is drawn instead: right after the title's
// HDR output pass, the same draw again, with the same pipeline and root
// arguments, into one of the hudless textures, while the interface layer it
// reads holds what the title cleared it to at the frame's start (its own
// clear colour and view, [`title_cleared`]). The layer is saved into a texture
// of ours before that clear and copied back after the draw, so the title
// finds it as it left it. The interface layer is the one view of the draw
// that is an 8-bit RGBA target of the picture's size and is cleared by the
// title (`crate::draw` `State::hdr_output_layer`); unsure, nothing is drawn
// and the reason is said once. The copy is the presented picture's own
// encoding (the same pass, the same format: PQ R10G10B10A2).
//
// `LARP_FG_HUDLESS_HDR=0` switches this off (frame generation then works as
// before it); `LARP_FG_HUDLESS_HDR=force` takes a layer never seen cleared as
// cleared to transparent black. `LARP_FG_HUDLESS=0` switches off both.
// ---------------------------------------------------------------------------

/// The title's HDR output pass: one full-screen triangle, no blend, into
/// the texture it presents under HDR10 output (vertex, pixel; seen in every
/// HDR session's log as the only pipeline drawing there).
pub(crate) const HDR_OUTPUT: [&str; 2] = ["8652ce3974dde3c4", "76cf21306691cd0c"];

// ---------------------------------------------------------------------------
// LARP_TRACE_HDR_UI: every draw into the HDR output pass's scene texture.
//
// Under HDR10 output the scene texture the HDR output pass reads (an
// R11G11B10 target, by `before_shown_target`'s log) already has the title's
// interface composited into it: no separate 8-bit RGBA interface layer is
// read by the pass itself ([`crate::draw::State::hdr_output_layer`] declines
// for that reason). To find which draw does the compositing, every draw of
// the frame into one colour target is kept (pipeline/shader hashes, blend
// state, viewport, the views it reads, recording order); when the HDR output
// pass is drawn, the ones that share its scene input's address are logged in
// order, so the alpha-blended, after-tonemap one(s) - the HUD/subtitle draws
// - stand out. One dump every `LARP_TRACE_HDR_UI` frames (default 120 with
// `=1`; any other integer sets the count; unset/`0`/`off` disables).
// ---------------------------------------------------------------------------

/// A draw of the frame into one colour target, kept for [`trace_dump`] while
/// [`trace_wanted`].
pub(crate) struct TraceDraw {
    pub(crate) order: u64,
    pub(crate) target: usize,
    pub(crate) pipeline: String,
    pub(crate) hashes: Vec<String>,
    pub(crate) triangle: bool,
    pub(crate) blend: String,
    pub(crate) viewport: String,
    pub(crate) inputs: Vec<String>,
}

static TRACE_BUF: Mutex<Vec<TraceDraw>> = Mutex::new(Vec::new());
static TRACE_ORDER: AtomicU64 = AtomicU64::new(0);
static TRACE_DUMPS: AtomicU64 = AtomicU64::new(0);

/// `LARP_TRACE_HDR_UI`: `0`/`off`/`false`/`no`/unset disables; `1` enables
/// with a dump every 120 frames; any other positive integer sets that
/// count. Independent of [`wanted`] and [`hdr_wanted`]: it traces draws
/// whether or not frame generation is on, so the HUD compositor can be
/// found with frame generation off too.
pub(crate) fn trace_wanted() -> Option<u64> {
    static EVERY: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        let every = match std::env::var("LARP_TRACE_HDR_UI").map(|v| v.trim().to_ascii_lowercase()) {
            Ok(v) if matches!(v.as_str(), "0" | "off" | "false" | "no" | "") => None,
            Ok(v) if v == "1" => Some(120),
            Ok(v) => v.parse::<u64>().ok().filter(|n| *n > 0),
            Err(_) => None,
        };
        if let Some(every) = every {
            tracing::info!(every, "hudless: LARP_TRACE_HDR_UI on, tracing draws into the HDR output pass's scene texture");
        }
        every
    })
}

/// Records one draw of the frame into `target` alone (no depth, one colour
/// target), for [`trace_dump`]. Cheap no-op unless [`trace_wanted`].
pub(crate) fn trace_record(
    target: usize,
    pipeline: &str,
    hashes: Vec<String>,
    triangle: bool,
    blend: String,
    viewport: String,
    inputs: Vec<String>,
) {
    if trace_wanted().is_none() {
        return;
    }
    let order = TRACE_ORDER.fetch_add(1, Ordering::Relaxed);
    let mut buf = lock(&TRACE_BUF);
    if buf.len() >= 4096 {
        buf.remove(0);
    }
    buf.push(TraceDraw {
        order,
        target,
        pipeline: pipeline.to_owned(),
        hashes,
        triangle,
        blend,
        viewport,
        inputs,
    });
}

/// At the HDR output pass's draw into presented texture `shown`, reading
/// scene texture `scene`: every [`trace_record`]ed draw of the frame into
/// `scene`, in recording order, then the buffer is cleared for the next
/// frame (the pass is drawn once a frame, so this is the frame boundary).
/// Logged every `N` frames ([`trace_wanted`]); a no-op otherwise.
pub(crate) fn trace_dump(shown: usize, scene: usize) {
    let Some(every) = trace_wanted() else { return };
    let mut buf = lock(&TRACE_BUF);
    let matches: Vec<&TraceDraw> = buf.iter().filter(|d| d.target == scene).collect();
    let n = TRACE_DUMPS.fetch_add(1, Ordering::Relaxed);
    if n % every == 0 {
        tracing::info!(
            shown = format_args!("{shown:#x}"),
            scene = format_args!("{scene:#x}"),
            draws = matches.len(),
            "LARP_TRACE_HDR_UI: draws into the HDR output pass's scene texture this frame, in order"
        );
        for d in &matches {
            tracing::info!(
                order = d.order,
                pipeline = %d.pipeline,
                hashes = ?d.hashes,
                triangle = d.triangle,
                blend = %d.blend,
                viewport = %d.viewport,
                inputs = ?d.inputs,
                "LARP_TRACE_HDR_UI: draw into the scene texture"
            );
        }
    }
    buf.clear();
}

/// What [`before_target_draw`] saw.
pub(crate) enum Seen {
    /// No draw into a texture the title presents.
    Not,
    /// The interface composite.
    Composite,
    /// Another pipeline into a presented texture: `first`, the first time it
    /// is seen (its views are worth a line); `hdr_output`, the title's HDR
    /// output pass with the HDR capture on ([`hdr_begin`]).
    Other { first: bool, hdr_output: bool },
}

/// What a draw into a texture the title presents, told it is the HDR output
/// pass, has to work with: [`crate::draw::State::before_shown_target`]'s
/// result for `hudless_redraw`.
pub(crate) enum HdrPlan {
    /// An 8-bit RGBA interface layer, as the title cleared it
    /// ([`hdr_output_layer`]/[`hdr_begin`]).
    Layer(This, Cleared),
    /// No such layer (this title): the HDR scene texture, read directly, a
    /// snapshot of which from before the interface was drawn into it is
    /// wanted of [`before_scene_hud_draw`]/[`hdr2_begin`].
    Scene(This),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HdrMode {
    Off,
    On,
    /// A layer never seen cleared is taken as cleared to transparent black.
    Force,
}

/// `LARP_FG_HUDLESS_HDR`: on by default; `0`/`off`/`false`/`no` off,
/// `force` see [`HdrMode::Force`]. Off too with `LARP_FG_HUDLESS=0`.
pub(crate) fn hdr_mode() -> HdrMode {
    static MODE: std::sync::OnceLock<HdrMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("LARP_FG_HUDLESS_HDR").map(|v| v.trim().to_ascii_lowercase()) {
            Ok(v) if matches!(v.as_str(), "0" | "off" | "false" | "no") => HdrMode::Off,
            Ok(v) if v == "force" => HdrMode::Force,
            _ => HdrMode::On,
        };
        if mode != HdrMode::On {
            tracing::info!(?mode, "hudless: LARP_FG_HUDLESS_HDR set, the HDR output pass's capture is {mode:?}");
        }
        mode
    })
}

/// Whether the HDR capture looks at anything now (cheap: atomics).
#[inline]
pub(crate) fn hdr_wanted() -> bool {
    wanted() && crate::hdr::active() && hdr_mode() != HdrMode::Off
}

/// The title's last full clears of render targets (texture address, its
/// colour, its view), while the HDR capture is on: what an interface layer
/// holds where there is no interface.
#[derive(Clone, Copy)]
pub(crate) struct Cleared {
    pub(crate) colour: [f32; 4],
    pub(crate) desc: Option<D3D12_RENDER_TARGET_VIEW_DESC>,
}

static CLEARS: Mutex<Vec<(usize, Cleared)>> = Mutex::new(Vec::new());

/// The title cleared the whole of title texture `resource` to `colour`
/// through a view described by `desc` (`crate::list` `clear_rtv`).
pub(crate) fn title_cleared(resource: This, colour: [f32; 4], desc: Option<D3D12_RENDER_TARGET_VIEW_DESC>) {
    if !hdr_wanted() {
        return;
    }
    let key = resource as usize;
    let mut clears = lock(&CLEARS);
    if let Some(at) = clears.iter().position(|(r, _)| *r == key) {
        clears.remove(at);
    } else if clears.len() >= 64 {
        clears.remove(0);
    }
    clears.push((key, Cleared { colour, desc }));
}

/// What the title last cleared title texture `resource` to, if it did.
pub(crate) fn cleared_to(resource: This) -> Option<Cleared> {
    lock(&CLEARS).iter().rev().find(|(r, _)| *r == resource as usize).map(|(_, c)| *c)
}

/// The draw of the colour without the interface under way in a list
/// ([`hdr_begin`] to [`hdr_end`]).
pub(crate) struct HdrRedraw {
    id: u64,
    texture: ID3D12Resource,
    layer: std::sync::Arc<crate::resource::HostTexture>,
    layout: u32,
    saved: ID3D12Resource,
    /// Our target view of `texture`, for the redraw.
    pub(crate) rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
}

/// Our textures the interface layer is saved into, by the layer's
/// description (one at a time: the title has one layer).
static SAVED: Mutex<Option<(u64, [u32; 2], i32, ID3D12Resource)>> = Mutex::new(None);

fn saved_texture(layer: &ID3D12Resource) -> Option<ID3D12Resource> {
    // SAFETY: a live texture.
    let desc = unsafe { layer.GetDesc() };
    let key = (desc.Width, [desc.Height, u32::from(desc.MipLevels)], desc.Format.0);
    let mut slot = lock(&SAVED);
    if let Some((w, hm, f, t)) = slot.as_ref()
        && (*w, *hm, *f) == key
    {
        return Some(t.clone());
    }
    let mut ours = desc;
    ours.Flags = D3D12_RESOURCE_FLAG_NONE;
    ours.Alignment = 0;
    let made = crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_DEST)?;
    *slot = Some((key.0, key.1, key.2, made.clone()));
    Some(made)
}

/// Says once why no colour without the interface is drawn under HDR.
pub(crate) fn hdr_refused(why: &str) {
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut said = lock(&SAID);
    if said.len() < 8 && !said.iter().any(|s| s == why) {
        said.push(why.to_owned());
        tracing::warn!(
            "frame generation: under HDR output no colour without the interface is drawn at the title's HDR \
             output pass: {why} (said once; the interface moves with the scene in generated frames)"
        );
    }
}

/// Right after the title's HDR output pass into presented title texture
/// `target` (format `format` by its view) recorded into `list`, reading the
/// interface layer `layer` that the title cleared as `cleared`: saves the
/// layer, clears it as the title did, takes a hudless texture to a target and
/// gives its view ([`HdrRedraw::rtv`]). The caller sets it as the only target,
/// draws the same draw again and calls [`hdr_end`]. None: nothing recorded.
pub(crate) fn hdr_begin(
    list: &HostList,
    target: This,
    format: DXGI_FORMAT,
    layer: This,
    cleared: Cleared,
) -> Option<HdrRedraw> {
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let host = crate::host::host()?;
    let texture = crate::resource::host_resource(target)?;
    let shown = texture.as_raw() as usize;
    let layer_copy = crate::resource::host_copy(layer)?;
    let Some(layout) = list.layout_now(&layer_copy) else {
        hdr_refused("the interface layer has more than one subresource");
        return None;
    };
    if layout == crate::barriers::LAYOUT_UNDEFINED {
        hdr_refused("the interface layer is in no layout at the pass");
        return None;
    }
    // Check format compatibility before claiming a ring slot.
    // SAFETY: a live texture.
    let target_desc = unsafe { texture.GetDesc() };
    let (_, ours_format) = copy_spec(&target_desc)?;
    if ours_format != format {
        hdr_refused(&format!("the pass writes format {} and the copies are {}", format.0, ours_format.0));
        return None;
    }
    let saved = saved_texture(&layer_copy.texture)?;
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let ours = hudless_texture(texture, shown, id, None)?;
    let l = &list.list;
    let whole = crate::barriers::WHOLE;
    use crate::barriers::{ACCESS_COPY_SOURCE, ACCESS_RENDER_TARGET, around, record_textures};
    let [to_read, read_back] = around(&layer_copy.texture, whole, layout, ACCESS_COPY_SOURCE);
    let [to_clear, clear_back] = around(&layer_copy.texture, whole, layout, ACCESS_RENDER_TARGET);
    let clear_view = host.rtv(1, Some(&layer_copy.texture), cleared.desc.as_ref());
    let view = D3D12_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_RTV { MipSlice: 0, PlaneSlice: 0 } },
    };
    let rtv = host.rtv(0, Some(&ours), Some(&view));
    // SAFETY: an open list; the layer in `layout` here (the list's own
    // record of it), taken to each use's layout and back; ours at rest as a
    // copy's destination.
    unsafe {
        record_textures(l, std::slice::from_ref(&to_read));
        l.CopyResource(&saved, &layer_copy.texture);
        record_textures(l, std::slice::from_ref(&read_back));
        record_textures(l, std::slice::from_ref(&to_clear));
        l.ClearRenderTargetView(clear_view, &cleared.colour, None);
        record_textures(l, std::slice::from_ref(&clear_back));
        l.ResourceBarrier(&[crate::host::transition(
            &ours,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        )]);
    }
    list.keep(&ours);
    list.keep(&saved);
    Some(HdrRedraw { id, texture: ours, layer: layer_copy, layout, saved, rtv })
}

/// After the redraw of [`hdr_begin`]: the layer given back what the title
/// left in it, ours back at rest, and the frame tagged with it.
pub(crate) fn hdr_end(list: &HostList, redraw: HdrRedraw) {
    let HdrRedraw { id, texture, layer, layout, saved, .. } = redraw;
    let l = &list.list;
    use crate::barriers::{ACCESS_COPY_DEST, WHOLE, around, record_textures};
    let [to_write, write_back] = around(&layer.texture, WHOLE, layout, ACCESS_COPY_DEST);
    // SAFETY: as in `hdr_begin`.
    unsafe {
        l.ResourceBarrier(&[
            crate::host::transition(&texture, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST),
            crate::host::transition(&saved, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE),
        ]);
        record_textures(l, std::slice::from_ref(&to_write));
        l.CopyResource(&layer.texture, &saved);
        record_textures(l, std::slice::from_ref(&write_back));
        l.ResourceBarrier(&[crate::host::transition(
            &saved,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
    }
    // SAFETY: a live texture.
    let desc = unsafe { layer.texture.GetDesc() };
    list.hold(Box::new(layer));
    list.mark_hudless(id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Ordering::Relaxed);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::info!(
            layer = format_args!("{}x{} format {}", desc.Width, desc.Height, desc.Format.0),
            "frame generation: under HDR output the colour without the interface is drawn by the title's HDR \
             output pass again with its interface layer cleared as the title clears it (first time)"
        );
    }
}

// ---------------------------------------------------------------------------
// LARP_FG_HUDLESS_HDR, the scene-snapshot path.
//
// `hdr_output_layer`'s picture (an 8-bit RGBA interface layer the HDR output
// pass reads beside the scene) does not hold for this title: `LARP_TRACE_HDR_UI`
// showed the HDR output pass reads one R11G11B10 scene texture and nothing
// else; the title's interface/subtitle compositor ([`HUD_IN_SCENE_HDR`]) draws
// straight into that same texture, alpha blended, after the tonemap pass and
// before the HDR output pass reads it. There is no separate layer to clear.
//
// Instead: right before [`HUD_IN_SCENE_HDR`] draws, the scene texture's
// current content (the tonemapped picture, no interface yet) is copied into
// one of ours ([`before_scene_hud_draw`]). At the title's HDR output pass
// later in the same frame, its scene input is swapped for that copy, the
// pass drawn again into one of our hudless textures ([`hdr2_begin`]), then
// the scene texture is put back as the title left it (its own draw, done
// for real before this one, already produced the presented, HUD'd frame;
// nothing of the title's reads the scene texture again this frame, but nor
// should it see altered content if it does) ([`hdr2_end`]).
//
// Gate: `LARP_FG_HUDLESS_HDR=0` (the same variable as the layer path; no
// scene is drawn without it). `hdr_output_layer` is tried first; this path
// only runs where that one declines for lack of a layer.
// ---------------------------------------------------------------------------

/// The title's HUD/subtitle compositor under HDR10 output: one full-screen,
/// alpha-blended triangle, drawn directly into the HDR scene texture after
/// the tonemap pass and before the title's HDR output pass reads it (found
/// by `LARP_TRACE_HDR_UI`, every frame, with a plain-alpha blend state).
pub(crate) const HUD_IN_SCENE_HDR: [&str; 2] = ["88f437208de70cbf", "6cf64d35bc433830"];

/// The pre-interface snapshot texture kept at the HDR scene's own format,
/// always resting in `D3D12_RESOURCE_STATE_COPY_SOURCE`:
/// - `before_scene_hud_draw` transitions `COPY_SOURCE -> COPY_DEST`, copies
///   from the scene texture, and transitions `COPY_DEST -> COPY_SOURCE`
///   (flushing its write and serializing against any earlier read/write).
/// - `hdr2_begin` reads it directly in `COPY_SOURCE` without needing to
///   depend on CPU worker-thread recording order; same-frame freshness is
///   enforced in GPU submission order by [`submitted_scene_snap`] / [`submitted`].
struct SceneSnapSlot {
    scene: usize,
    key_desc: (u32, u32, i32),
    texture: ID3D12Resource,
}

static SCENE_SNAP_SLOT: Mutex<Option<SceneSnapSlot>> = Mutex::new(None);

/// Scratch texture at the HDR scene's format holding the title's post-HUD
/// scene across [`hdr2_begin`]..[`hdr2_end`], resting in `COPY_DEST`.
static SCENE_SAVED: Mutex<Option<(u32, u32, i32, ID3D12Resource)>> = Mutex::new(None);

fn scene_snap_texture(scene: usize, source: &ID3D12Resource) -> Option<ID3D12Resource> {
    // SAFETY: a live texture.
    let desc = unsafe { source.GetDesc() };
    let key_desc = (desc.Width as u32, desc.Height, desc.Format.0);
    let mut cell = lock(&SCENE_SNAP_SLOT);
    if let Some(slot) = cell.as_mut()
        && slot.key_desc == key_desc
    {
        slot.scene = scene;
        return Some(slot.texture.clone());
    }
    let mut ours = desc;
    ours.Flags = D3D12_RESOURCE_FLAG_NONE;
    ours.Alignment = 0;
    let made = crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_SOURCE)?;
    *cell = Some(SceneSnapSlot { scene, key_desc, texture: made.clone() });
    Some(made)
}

fn scene_saved_texture(source: &ID3D12Resource) -> Option<ID3D12Resource> {
    // SAFETY: a live texture.
    let desc = unsafe { source.GetDesc() };
    let key = (desc.Width as u32, desc.Height, desc.Format.0);
    let mut cell = lock(&SCENE_SAVED);
    if let Some((w, h, f, t)) = cell.as_ref()
        && (*w, *h, *f) == key
    {
        return Some(t.clone());
    }
    let mut ours = desc;
    ours.Flags = D3D12_RESOURCE_FLAG_NONE;
    ours.Alignment = 0;
    let made = crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_DEST)?;
    *cell = Some((key.0, key.1, key.2, made.clone()));
    Some(made)
}

/// Before a draw of `pipeline` into `target` alone (no depth): if the draw is
/// the title's HDR interface compositor ([`HUD_IN_SCENE_HDR`]; `triangle`: one
/// triangle, one instance) while the HDR capture is on ([`hdr_wanted`]), the
/// target's current content (tonemapped scene, no interface yet) is copied into
/// our `pre_hud` texture with full `COPY_SOURCE <-> COPY_DEST` synchronization
/// and the host list is marked so [`submitted_scene_snap`] validates it in GPU
/// submission order.
pub(crate) fn before_scene_hud_draw(list: &HostList, target: This, pipeline: &HostPipeline, triangle: bool) {
    if !triangle || !hdr_wanted() {
        return;
    }
    if !HUD_IN_SCENE_HDR.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash)) {
        return;
    }
    let Some(texture) = crate::resource::host_copy(target) else { return };
    if texture.shape() != [1, 1, 1] {
        hdr_refused("the HDR scene texture has more than one subresource (LARP_FG_HUDLESS_HDR scene path)");
        return;
    }
    let Some(copy) = scene_snap_texture(target as usize, &texture.texture) else { return };
    // Right before a render-target draw into `scene`, D3D12 requires `scene`
    // to be in `LAYOUT_RENDER_TARGET`. Do not rely on `list.layout_now`, which
    // falls back to the last submitted list's layout when an earlier unsubmitted
    // worker list transitioned `scene` to `RENDER_TARGET`.
    let [to, back] = crate::barriers::around(
        &texture.texture,
        crate::barriers::WHOLE,
        crate::barriers::LAYOUT_RENDER_TARGET,
        crate::barriers::ACCESS_COPY_SOURCE,
    );
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
    // SAFETY: an open list; `scene` in copy-source layout; `copy` rests in
    // `COPY_SOURCE`, transitioned to `COPY_DEST` for the write and back to
    // `COPY_SOURCE` to flush caches before `hdr2_begin` reads it.
    unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(
            &copy,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        list.list.CopyResource(&copy, &texture.texture);
        list.list.ResourceBarrier(&[crate::host::transition(
            &copy,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
    }
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    let copy_key = copy.as_raw() as usize;
    list.keep(&copy);
    list.hold(Box::new(texture.clone()));
    list.mark_scene_snap(target as usize, copy_key);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        // SAFETY: a live texture.
        let desc = unsafe { texture.texture.GetDesc() };
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            "frame generation: under HDR output the HDR scene texture is copied before the title's interface \
             compositor draws into it directly (LARP_FG_HUDLESS_HDR scene path, first time)"
        );
    }
}

/// The redraw of [`hdr2_begin`] to [`hdr2_end`]: the title's HDR output pass
/// drawn again, its scene input swapped for the picture before the
/// interface.
pub(crate) struct Hdr2Redraw {
    id: u64,
    texture: ID3D12Resource,
    scene: ID3D12Resource,
    scene_layout: u32,
    scene_saved: ID3D12Resource,
    /// Our target view of `texture`, for the redraw.
    pub(crate) rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
}

/// Right after the title's HDR output pass into presented title texture
/// `target` (format `format` by its view), reading HDR scene texture
/// `scene`: if [`before_scene_hud_draw`] has registered a pre-HUD snapshot
/// texture for `scene`, swaps `scene` for that snapshot (`pre_hud`, already in
/// `COPY_SOURCE`), readies a ring HUDless texture ([`Hdr2Redraw::rtv`]) for the
/// redraw, and restores `scene` in [`hdr2_end`]. Same-frame freshness is
/// enforced in GPU submission order by [`submitted_scene_snap`] / [`submitted`];
/// any frame where no fresh snapshot was submitted before this pass is refused
/// cleanly and hands FG no HUDless texture for that frame.
pub(crate) fn hdr2_begin(list: &HostList, target: This, format: DXGI_FORMAT, scene: This) -> Option<Hdr2Redraw> {
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let host = crate::host::host()?;
    let texture = crate::resource::host_resource(target)?;
    let shown = texture.as_raw() as usize;
    let scene_copy = crate::resource::host_copy(scene)?;
    let scene_texture = scene_copy.texture.clone();
    // SAFETY: a live texture.
    let scene_desc = unsafe { scene_texture.GetDesc() };
    let scene_key_desc = (scene_desc.Width as u32, scene_desc.Height, scene_desc.Format.0);
    let pre_hud = {
        let snap = lock(&SCENE_SNAP_SLOT);
        match snap.as_ref() {
            Some(slot) if slot.scene == scene as usize && slot.key_desc == scene_key_desc => slot.texture.clone(),
            _ => {
                drop(snap);
                hdr_refused(
                    "no snapshot of the HDR scene texture was registered before its interface draw \
                     (LARP_FG_HUDLESS_HDR scene path)",
                );
                return None;
            }
        }
    };
    let Some(layout) = list.layout_now(&scene_copy) else {
        MIN_COUNTS[MIN_BAD_LAYOUT].fetch_add(1, Ordering::Relaxed);
        hdr_refused("the HDR scene texture has more than one subresource at the output pass");
        return None;
    };
    if !crate::barriers::holds(layout, crate::barriers::ACCESS_SHADER_RESOURCE) {
        MIN_COUNTS[MIN_BAD_LAYOUT].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // Check format compatibility before claiming a ring slot.
    // SAFETY: a live texture.
    let target_desc = unsafe { texture.GetDesc() };
    let (_, ours_format) = copy_spec(&target_desc)?;
    if ours_format != format {
        hdr_refused(&format!("the pass writes format {} and the copies are {}", format.0, ours_format.0));
        return None;
    }
    let scene_saved = scene_saved_texture(&scene_texture)?;
    let pre_hud_key = pre_hud.as_raw() as usize;
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let ours = hudless_texture(texture, shown, id, Some((scene as usize, pre_hud_key)))?;
    let l = &list.list;
    let whole = crate::barriers::WHOLE;
    use crate::barriers::{ACCESS_COPY_DEST, ACCESS_COPY_SOURCE, around, record_textures};
    let [to_read, read_back] = around(&scene_texture, whole, layout, ACCESS_COPY_SOURCE);
    let [to_write, write_back] = around(&scene_texture, whole, layout, ACCESS_COPY_DEST);
    // SAFETY: an open list; `scene_texture` in valid shader-read `layout`,
    // `pre_hud` at rest in `COPY_SOURCE` (flushed by `before_scene_hud_draw`),
    // `scene_saved` and `ours` at rest in `COPY_DEST`.
    unsafe {
        record_textures(l, std::slice::from_ref(&to_read));
        l.CopyResource(&scene_saved, &scene_texture);
        record_textures(l, std::slice::from_ref(&read_back));
        record_textures(l, std::slice::from_ref(&to_write));
        l.CopyResource(&scene_texture, &pre_hud);
        record_textures(l, std::slice::from_ref(&write_back));
        l.ResourceBarrier(&[crate::host::transition(
            &ours,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        )]);
    }
    let view = D3D12_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_RTV { MipSlice: 0, PlaneSlice: 0 } },
    };
    let rtv = host.rtv(0, Some(&ours), Some(&view));
    list.keep(&ours);
    list.keep(&pre_hud);
    list.keep(&scene_saved);
    list.hold(Box::new(scene_copy));
    Some(Hdr2Redraw { id, texture: ours, scene: scene_texture, scene_layout: layout, scene_saved, rtv })
}

/// After the redraw of [`hdr2_begin`]: the HDR scene texture given back what
/// the title left in it, and the host list tagged with the hudless capture id
/// for submission-order validation ([`submitted`]).
pub(crate) fn hdr2_end(list: &HostList, redraw: Hdr2Redraw) {
    let Hdr2Redraw { id, texture, scene, scene_layout, scene_saved, .. } = redraw;
    let l = &list.list;
    use crate::barriers::{ACCESS_COPY_DEST, WHOLE, around, record_textures};
    let [to_write, write_back] = around(&scene, WHOLE, scene_layout, ACCESS_COPY_DEST);
    // SAFETY: as in `hdr2_begin`.
    unsafe {
        l.ResourceBarrier(&[
            crate::host::transition(&texture, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST),
            crate::host::transition(&scene_saved, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE),
        ]);
        record_textures(l, std::slice::from_ref(&to_write));
        l.CopyResource(&scene, &scene_saved);
        record_textures(l, std::slice::from_ref(&write_back));
        l.ResourceBarrier(&[crate::host::transition(
            &scene_saved,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
    }
    list.mark_hudless(id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Ordering::Relaxed);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::info!(
            "frame generation: under HDR output the colour without the interface is drawn by the title's HDR \
             output pass again, its scene input swapped for the picture from before the interface draw directly \
             into it (LARP_FG_HUDLESS_HDR scene path, first time)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_BUFFER;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_SAMPLE_DESC,
    };

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct FakeTex {
        key: usize,
        size: [u32; 2],
    }

    struct FakeAlloc {
        next_key: usize,
    }

    impl FakeAlloc {
        fn new() -> Self {
            Self { next_key: 100 }
        }
        fn make(&mut self, size: [u32; 2]) -> (FakeTex, usize) {
            let key = self.next_key;
            self.next_key += 1;
            (FakeTex { key, size }, key)
        }
    }

    #[test]
    fn ring_never_overwrites_leased_or_in_flight_slot() {
        let mut ring = HudlessRing::new();
        let mut alloc = FakeAlloc::new();
        let size = [3840, 2160];
        let target = 0xA03C_860usize;

        // Present HUD_RING frames while FG still holds leases (GPU not finished).
        let mut leases = Vec::new();
        for f in 1..=(HUD_RING as u64) {
            let tex = ring
                .acquire(f, target, size, 24, None, 0, || Some(alloc.make(size)))
                .expect("free slot");
            assert_eq!(ring.submitted(f, f, f), SubmitOutcome::Accepted);
            let out = ring.presented(target, f, f);
            assert_eq!(out.mismatched, 0);
            let lease = out.lease.expect("leased");
            assert_eq!(lease.texture.key, tex.key);
            leases.push(lease);
        }

        // All HUD_RING slots are actively leased to FG -> next acquire MUST refuse.
        let busy = ring.acquire(
            HUD_RING as u64 + 1,
            target,
            size,
            24,
            None,
            HUD_RING as u64,
            || Some(alloc.make(size)),
        );
        assert_eq!(busy, Err(AcquireError::RingBusy));

        // Dropping lease 0 while GPU fence has NOT yet passed its submission (fence 1 > finished 0)
        // must STILL keep slot 0 busy.
        let freed_key = leases[0].texture.key;
        leases.remove(0);
        let still_in_flight = ring.acquire(
            HUD_RING as u64 + 2,
            target,
            size,
            24,
            None,
            0,
            || Some(alloc.make(size)),
        );
        assert_eq!(still_in_flight, Err(AcquireError::RingBusy));

        // Once GPU fence passes submission 1, slot 0 becomes reusable.
        let reused = ring
            .acquire(HUD_RING as u64 + 3, target, size, 24, None, 1, || Some(alloc.make(size)))
            .expect("slot 0 reusable after lease drop and fence completion");
        assert_eq!(reused.texture_key(), freed_key);
    }

    impl FakeTex {
        fn texture_key(&self) -> usize {
            self.key
        }
    }

    #[test]
    fn frame_tag_check_refuses_stale_and_future_entries_and_counts_them() {
        let mut ring = HudlessRing::new();
        let mut alloc = FakeAlloc::new();
        let size = [3840, 2160];
        let target = 0xA03C_860usize;

        // Frame 10 submitted, never presented -> Frame 12 presents same target with no fresh capture.
        let _ = ring.acquire(1, target, size, 24, None, 0, || Some(alloc.make(size))).unwrap();
        assert_eq!(ring.submitted(1, 10, 10), SubmitOutcome::Accepted);

        let out = ring.presented(target, 12, 12);
        assert!(out.lease.is_none(), "stale frame 10 entry must never be handed to frame 12");
        assert_eq!(out.mismatched, 1);

        // Future-tagged entry (frame 15) on same target must be refused for frame 14 and counted,
        // while remaining available for frame 15.
        let tex15 = ring.acquire(2, target, size, 24, None, 10, || Some(alloc.make(size))).unwrap();
        assert_eq!(ring.submitted(2, 15, 15), SubmitOutcome::Accepted);

        let out14 = ring.presented(target, 14, 14);
        assert!(out14.lease.is_none());
        assert_eq!(out14.mismatched, 1);

        let out15 = ring.presented(target, 15, 15);
        assert_eq!(out15.mismatched, 0);
        assert_eq!(out15.lease.unwrap().texture.key, tex15.key);
    }

    #[test]
    fn same_frame_duplicate_selects_newest_copy() {
        let mut ring = HudlessRing::new();
        let mut alloc = FakeAlloc::new();
        let size = [3840, 2160];
        let target = 0xA03C_860usize;

        let older = ring.acquire(1, target, size, 24, None, 0, || Some(alloc.make(size))).unwrap();
        let newer = ring.acquire(2, target, size, 24, None, 0, || Some(alloc.make(size))).unwrap();
        assert_ne!(older.key, newer.key);
        assert_eq!(ring.submitted(1, 5, 5), SubmitOutcome::Accepted);
        assert_eq!(ring.submitted(2, 5, 6), SubmitOutcome::Accepted);

        let out = ring.presented(target, 5, 6);
        assert_eq!(out.mismatched, 0);
        assert_eq!(out.lease.unwrap().texture.key, newer.key);
    }

    #[test]
    fn scene_snap_requires_fresh_same_frame_submission() {
        let mut ring = HudlessRing::new();
        let mut alloc = FakeAlloc::new();
        let size = [3840, 2160];
        let target = 0xA03C_860usize;
        let scene = 0xD55D_F230usize;
        let snap_key = 0x5AA0_0001usize;

        // Case 1: HDR_OUTPUT recorded BEFORE HUD_IN_SCENE_HDR on CPU (parallel workers),
        // then submitted in GPU order (HUD first, HDR_OUTPUT second) in Frame 20 -> ACCEPTED.
        let tex20 = ring
            .acquire(1, target, size, 24, Some((scene, snap_key)), 0, || Some(alloc.make(size)))
            .unwrap();
        ring.submitted_scene_snap(scene, snap_key, 20);
        assert_eq!(ring.submitted(1, 20, 20), SubmitOutcome::Accepted);
        let out20 = ring.presented(target, 20, 20);
        assert_eq!(out20.mismatched, 0);
        assert_eq!(out20.lease.unwrap().texture.key, tex20.key);

        // Case 2: No scene snapshot submitted in Frame 21 -> REJECTED (FG gets None, never Frame 20's).
        let _ = ring
            .acquire(2, target, size, 24, Some((scene, snap_key)), 20, || Some(alloc.make(size)))
            .unwrap();
        assert_eq!(ring.submitted(2, 21, 21), SubmitOutcome::RejectedMissingSnap);
        assert!(ring.presented(target, 21, 21).lease.is_none());

        // Case 3: Scene snapshot submitted in Frame 22 without HDR_OUTPUT, then Frame 23 runs HDR_OUTPUT
        // without a Frame 23 snapshot -> stale Frame 22 snapshot expired/mismatched -> REJECTED.
        ring.submitted_scene_snap(scene, snap_key, 22);
        let _ = ring.presented(target, 22, 22);
        let _ = ring
            .acquire(3, target, size, 24, Some((scene, snap_key)), 22, || Some(alloc.make(size)))
            .unwrap();
        assert_eq!(ring.submitted(3, 23, 23), SubmitOutcome::RejectedMissingSnap);
        assert!(ring.presented(target, 23, 23).lease.is_none());

        // Case 4: Wrong scene address or wrong snapshot key in same frame -> REJECTED.
        ring.submitted_scene_snap(scene + 0x100, snap_key, 24);
        let _ = ring
            .acquire(4, target, size, 24, Some((scene, snap_key)), 23, || Some(alloc.make(size)))
            .unwrap();
        assert_eq!(ring.submitted(4, 24, 24), SubmitOutcome::RejectedMissingSnap);
        assert!(ring.presented(target, 24, 24).lease.is_none());
    }

    #[test]
    fn discard_releases_pending_slot_immediately() {
        let mut ring = HudlessRing::new();
        let mut alloc = FakeAlloc::new();
        let size = [3840, 2160];
        let target = 0xA03C_860usize;

        for i in 1..=(HUD_RING as u64) {
            let _ = ring.acquire(i, target, size, 24, None, 0, || Some(alloc.make(size))).unwrap();
        }
        assert_eq!(
            ring.acquire(HUD_RING as u64 + 1, target, size, 24, None, 0, || Some(alloc.make(size))),
            Err(AcquireError::RingBusy)
        );
        assert!(ring.discard(1));
        assert!(!ring.discard(1));
        assert!(ring.acquire(HUD_RING as u64 + 2, target, size, 24, None, 0, || Some(alloc.make(size))).is_ok());
    }

    #[test]
    fn copy_spec_accepts_plain_swap_formats_and_rejects_invalid_descs() {
        let plain = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 3840,
            Height: 2160,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R10G10B10A2_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        assert_eq!(copy_spec(&plain), Some(([3840, 2160], DXGI_FORMAT_R10G10B10A2_UNORM)));
        assert_eq!(
            copy_spec(&D3D12_RESOURCE_DESC { Format: DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, ..plain }),
            Some(([3840, 2160], DXGI_FORMAT_R8G8B8A8_UNORM))
        );
        assert_eq!(
            copy_spec(&D3D12_RESOURCE_DESC { Format: DXGI_FORMAT_R16G16B16A16_FLOAT, ..plain }),
            Some(([3840, 2160], DXGI_FORMAT_R16G16B16A16_FLOAT))
        );
        assert_eq!(copy_spec(&D3D12_RESOURCE_DESC { MipLevels: 2, ..plain }), None);
        assert_eq!(copy_spec(&D3D12_RESOURCE_DESC { DepthOrArraySize: 2, ..plain }), None);
        assert_eq!(copy_spec(&D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, ..plain }), None);
        assert_eq!(copy_spec(&D3D12_RESOURCE_DESC { Format: DXGI_FORMAT_R32_FLOAT, ..plain }), None);
    }
}
