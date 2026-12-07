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
//! For single-plane HDR10 (`LARP_HDR=1`, `DXGI_FORMAT_R10G10B10A2_UNORM` PQ),
//! the title splits frame-end into two passes: [`HDR_INTERFACE_COMPOSITE`]
//! alpha-blends SDR UI onto an intermediate linear HDR buffer
//! (`DXGI_FORMAT_R11G11B10_FLOAT`, not in `SHOWN`), and [`HDR_DISPLAY_OUTPUT`]
//! tonemaps and PQ-encodes that buffer (`t257` at slot 0, entry 2) into the
//! presented texture (`blend=false`). We snapshot the clean linear HDR buffer
//! before the first [`HDR_INTERFACE_COMPOSITE`] draw, then replay
//! [`HDR_DISPLAY_OUTPUT`] once into a dedicated `ALLOW_RENDER_TARGET` HUDless
//! texture with only `t257` swapped to the clean snapshot.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    ID3D12Resource,
};
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::{HostPipeline, Stage};

/// The title's interface composite where the interface is no plane of the
/// present: one triangle that blends the interface target over the
/// frame's colour, the frame's last draw into the texture it presents.
/// The hashes are the shaders' content hashes (`pipeline.rs` `Shader::hash`,
/// blake3's first 16 hex digits), as `victory-gpu` names the same draw.
pub(crate) const INTERFACE_COMPOSITE: [&str; 2] = ["0602c2384acbb3b2", "a78d088fa55aa495"];

/// HDR10 pass 1 (`VS_Blit_8e9c2e8a_Wrapped` + `PS_BlitUISDRToBackbuffer_8e9c2e8a_Wrapped`):
/// blends SDR UI onto the intermediate linear HDR buffer (`R11G11B10_FLOAT`).
pub(crate) const HDR_INTERFACE_COMPOSITE: [&str; 2] = ["88f437208de70cbf", "6cf64d35bc433830"];

/// HDR10 pass 2 (`VS_Blit_8811c139_Wrapped` + `PS_BlitHDRACES_8811c139_Wrapped`):
/// tonemaps and PQ-encodes `t257` (slot 0, entry 2) into presented `R10G10B10A2_UNORM`.
pub(crate) const HDR_DISPLAY_OUTPUT: [&str; 2] = ["8652ce3974dde3c4", "76cf21306691cd0c"];

/// Descriptor-table slot and 32-byte entry index (`table_offset_dwords / 8`) of `t257`.
pub(crate) const HDR_SCENE_TABLE_SLOT: u8 = 0;
pub(crate) const HDR_SCENE_TABLE_INDEX: usize = 2;

/// Precomputed classification on [`HostPipeline`] for O(1) checks on the draw hot path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PipelineKind {
    Other,
    SdrInterfaceComposite,
    HdrInterfaceComposite,
    HdrDisplayOutput,
}

pub(crate) fn classify(stages: &[Stage]) -> PipelineKind {
    classify_hashes(stages.iter().map(|s| s.shader.hash.as_str()))
}

pub(crate) fn classify_hashes<'a>(hashes: impl IntoIterator<Item = &'a str>) -> PipelineKind {
    let (mut sdr, mut hdr_ui, mut hdr_out) = (0u8, 0u8, 0u8);
    for h in hashes {
        if h == INTERFACE_COMPOSITE[0] { sdr |= 1; }
        else if h == INTERFACE_COMPOSITE[1] { sdr |= 2; }
        else if h == HDR_INTERFACE_COMPOSITE[0] { hdr_ui |= 1; }
        else if h == HDR_INTERFACE_COMPOSITE[1] { hdr_ui |= 2; }
        else if h == HDR_DISPLAY_OUTPUT[0] { hdr_out |= 1; }
        else if h == HDR_DISPLAY_OUTPUT[1] { hdr_out |= 2; }
    }
    match (sdr == 3, hdr_ui == 3, hdr_out == 3) {
        (true, _, _) => PipelineKind::SdrInterfaceComposite,
        (_, true, _) => PipelineKind::HdrInterfaceComposite,
        (_, _, true) => PipelineKind::HdrDisplayOutput,
        _ => PipelineKind::Other,
    }
}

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

/// A copy of a presented texture taken in front of the interface composite.
#[derive(Debug, PartialEq, Eq)]
struct Entry<T> {
    id: u64,
    /// The host texture copied (its address).
    target: usize,
    texture: T,
}

type Copied = Entry<ID3D12Resource>;

/// The copies recorded in lists not submitted yet, and those submitted and
/// not presented yet, in submission order.
static HUD_PENDING: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_SUBMITTED: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Intermediate clean linear HDR scene snapshots captured ahead of [`HDR_INTERFACE_COMPOSITE`].
static HDR_SCENE_PENDING: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HDR_SCENE_SUBMITTED: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HDR_SCENE_NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// The textures the copies go to in turn (a present reads one while later
/// lists may already be recorded), with their size and format.
struct HudlessTextures {
    size: [u32; 2],
    format: i32,
    render_target: bool,
    textures: [ID3D12Resource; 4],
}

static HUD_TEXTURES: Mutex<Option<HudlessTextures>> = Mutex::new(None);
static HDR_SCENE_TEXTURES: Mutex<Option<HudlessTextures>> = Mutex::new(None);

// Since the last line about it (every ten seconds): copies recorded,
// presents tagged with one, presents with frame generation on that had
// none, composite draws, those after a copy in their list, draws of other
// pipelines into a presented texture, copies with no free texture.
static HUD_COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const HUD_COPIES: usize = 0;
const HUD_TAGGED: usize = 1;
const HUD_MISSING: usize = 2;
const HUD_COMPOSITES: usize = 3;
const HUD_AGAIN: usize = 4;
const HUD_OTHERS: usize = 5;
const HUD_BUSY: usize = 6;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the card's time in the copy [`before_target_draw`] records goes
/// under (`crate::cardzones`): the draw behind it takes a mark of its own.
pub(crate) const CARD_COPY: &str =
    "layer: frame generation's copy of the colour without the interface";

/// Skips redundant HDR scene snapshots when `target` already has an unconsumed
/// snapshot in this list (`list_scene_id`) or in `submitted`.
fn hdr_scene_already_captured<T>(
    pending: &[Entry<T>],
    submitted: &[Entry<T>],
    list_scene_id: u64,
    target: usize,
) -> bool {
    (list_scene_id != 0 && pending.iter().any(|c| c.id == list_scene_id && c.target == target))
        || submitted.iter().any(|c| c.target == target)
}

/// Consumes the clean linear HDR snapshot for `target`: same list first, then
/// `submitted` (FIFO), then another unsubmitted list in `pending` (FIFO).
fn take_hdr_scene_from<T>(
    pending: &mut Vec<Entry<T>>,
    submitted: &mut Vec<Entry<T>>,
    list_scene_id: u64,
    target: usize,
) -> Option<(T, bool)> {
    if list_scene_id != 0
        && let Some(i) = pending.iter().position(|c| c.id == list_scene_id && c.target == target)
    {
        return Some((pending.remove(i).texture, true));
    }
    if let Some(i) = submitted.iter().position(|c| c.target == target) {
        return Some((submitted.remove(i).texture, false));
    }
    pending
        .iter()
        .position(|c| c.target == target)
        .map(|i| (pending.remove(i).texture, false))
}

fn promote_entry<T>(pending: &mut Vec<Entry<T>>, submitted: &mut Vec<Entry<T>>, id: u64, cap: usize) {
    let Some(copied) = pending.iter().position(|c| c.id == id).map(|i| pending.swap_remove(i)) else { return };
    while submitted.len() >= cap {
        submitted.remove(0);
    }
    submitted.push(copied);
}

/// Clones `table_words`, pads to `reach.max(HDR_SCENE_TABLE_INDEX + 1)` with
/// `null_slot`, and replaces `t257` ([`HDR_SCENE_TABLE_INDEX`]) with `scene_srv_slot`.
pub(crate) fn patch_hdr_table_words(table_words: &[u32], reach: usize, null_slot: u32, scene_srv_slot: u32) -> Vec<u32> {
    let min_len = reach.max(HDR_SCENE_TABLE_INDEX + 1);
    let mut words = Vec::with_capacity(table_words.len().max(min_len));
    words.extend_from_slice(table_words);
    if words.len() < min_len {
        words.resize(min_len, null_slot);
    }
    words[HDR_SCENE_TABLE_INDEX] = scene_srv_slot;
    words
}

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
pub(crate) fn before_target_draw(list: &HostList, target: This, pipeline: &HostPipeline, triangle: bool) {
    if pipeline.hudless == PipelineKind::HdrInterfaceComposite {
        capture_hdr_scene(list, target, pipeline);
        return;
    }
    let Some(texture) = crate::resource::host_resource(target) else { return };
    let shown = texture.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown) {
        return;
    }
    if pipeline.hudless == PipelineKind::HdrDisplayOutput && triangle {
        // Handled right after `DrawInstanced` via `begin_hdr_replay` / `finish_hdr_replay`.
        return;
    }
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
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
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
    let Some(copy) = hudless_texture(texture, id, false) else { return };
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
    let mut pending = lock(&HUD_PENDING);
    pending.retain(|c| id.saturating_sub(c.id) < 16);
    pending.push(Copied { id, target: shown, texture: copy });
    drop(pending);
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
}

/// Snapshots the clean linear HDR target right before [`HDR_INTERFACE_COMPOSITE`].
fn capture_hdr_scene(list: &HostList, target: This, pipeline: &HostPipeline) {
    let Some(texture) = crate::resource::host_resource(target) else { return };
    let Some(host_texture) = crate::resource::host_copy(target) else { return };
    if host_texture.rest().is_some() {
        return;
    }
    let target_addr = texture.as_raw() as usize;
    if hdr_scene_already_captured(&lock(&HDR_SCENE_PENDING), &lock(&HDR_SCENE_SUBMITTED), list.hdr_scene(), target_addr) {
        return;
    }
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.DepthOrArraySize != 1 || desc.SampleDesc.Count != 1 {
        return;
    }
    let id = HDR_SCENE_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(copy) = hdr_scene_texture(&desc, id) else { return };
    let whole = desc.MipLevels == 1;
    let sub = if whole { crate::barriers::WHOLE } else { [0, 0, 0, 0, 0, 0] };
    crate::cardzones::own(list, CARD_COPY);
    // Immediately before a draw writing `texture` via `OMSetRenderTargets`:
    // subresource 0 is guaranteed by D3D12 layout compatibility to be in `LAYOUT_RENDER_TARGET`.
    let [to, back] = crate::barriers::around(texture, sub, crate::barriers::LAYOUT_RENDER_TARGET, crate::barriers::ACCESS_COPY_SOURCE);
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
    let sub0 = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(r.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    // SAFETY: an open list; `copy` rests in `PIXEL_SHADER_RESOURCE` and returns there after the copy
    // so the subsequent `HDR_DISPLAY_OUTPUT` replay can sample it with no extra barrier.
    unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(&copy, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
        if whole {
            list.list.CopyResource(&copy, texture);
        } else {
            let (dst_loc, src_loc) = (sub0(&copy), sub0(texture));
            list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            std::mem::ManuallyDrop::into_inner(dst_loc.pResource);
            std::mem::ManuallyDrop::into_inner(src_loc.pResource);
        }
        list.list.ResourceBarrier(&[crate::host::transition(&copy, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
    }
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(&copy);
    list.hold(Box::new(host_texture));
    let mut pending = lock(&HDR_SCENE_PENDING);
    pending.retain(|c| id.saturating_sub(c.id) < 16);
    pending.push(Copied { id, target: target_addr, texture: copy });
    drop(pending);
    list.mark_hdr_scene(id);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::info!(
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            mips = desc.MipLevels,
            pipeline = %pipeline.name,
            "frame generation: clean HDR linear scene copied in front of UI composite (first time)"
        );
    }
}

/// Prepared state for replaying [`HDR_DISPLAY_OUTPUT`] with the clean linear HDR snapshot.
pub(crate) struct HdrReplay {
    id: u64,
    shown: usize,
    pub(crate) scene: ID3D12Resource,
    pub(crate) output: ID3D12Resource,
}

/// Begins an HDR10 HUDless replay right after [`HDR_DISPLAY_OUTPUT`] drew into `target`
/// reading linear scene resource `src_addr` (`t257`).
pub(crate) fn begin_hdr_replay(list: &HostList, target: This, src_addr: usize) -> Option<HdrReplay> {
    let shown_tex = crate::resource::host_resource(target)?;
    let shown = shown_tex.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown) {
        return None;
    }
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let (scene, consumed_list) =
        take_hdr_scene_from(&mut lock(&HDR_SCENE_PENDING), &mut lock(&HDR_SCENE_SUBMITTED), list.hdr_scene(), src_addr)?;
    if consumed_list {
        let _ = list.take_hdr_scene();
    }
    HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Ordering::Relaxed);
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let output = hudless_texture(shown_tex, id, true)?;
    Some(HdrReplay { id, shown, scene, output })
}

/// Commits a completed HDR10 HUDless replay into `HUD_PENDING` and marks `list`.
pub(crate) fn finish_hdr_replay(list: &HostList, replay: HdrReplay, pipeline: &HostPipeline) {
    let mut pending = lock(&HUD_PENDING);
    pending.retain(|c| replay.id.saturating_sub(c.id) < 16);
    pending.push(Copied { id: replay.id, target: replay.shown, texture: replay.output.clone() });
    drop(pending);
    list.mark_hudless(replay.id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Ordering::Relaxed);
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        // SAFETY: live textures.
        let (out_desc, scene_desc) = unsafe { (replay.output.GetDesc(), replay.scene.GetDesc()) };
        tracing::info!(
            width = out_desc.Width,
            height = out_desc.Height,
            format = out_desc.Format.0,
            scene_format = scene_desc.Format.0,
            pipeline = %pipeline.name,
            "frame generation: HDR10 hudless frame rendered via display-output replay (first time)"
        );
    }
}

/// Picks the first ring texture from `id` on not referenced by `pending` or `submitted`.
fn pick_free(
    textures: &[ID3D12Resource; 4],
    pending: &[Copied],
    submitted: &[Copied],
    id: u64,
) -> Option<ID3D12Resource> {
    let busy = |t: &ID3D12Resource| {
        let at = t.as_raw() as usize;
        pending.iter().chain(submitted.iter()).any(|c| c.texture.as_raw() as usize == at)
    };
    for i in 0..4 {
        let pick = (id as usize + i) % 4;
        if !busy(&textures[pick]) {
            return Some(textures[pick].clone());
        }
    }
    HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed);
    None
}

fn hdr_scene_texture(desc: &D3D12_RESOURCE_DESC, id: u64) -> Option<ID3D12Resource> {
    let (size, format) = ([desc.Width as u32, desc.Height], desc.Format);
    let mut slot = lock(&HDR_SCENE_TEXTURES);
    if slot.as_ref().is_none_or(|t| t.size != size || t.format != format.0) {
        let mut ours = *desc;
        ours.MipLevels = 1;
        ours.Flags = D3D12_RESOURCE_FLAG_NONE;
        ours.Alignment = 0;
        let textures: [ID3D12Resource; 4] = (0..4)
            .map(|_| crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE))
            .collect::<Option<Vec<_>>>()?
            .try_into()
            .ok()?;
        *slot = Some(HudlessTextures { size, format: format.0, render_target: false, textures });
    }
    pick_free(&slot.as_ref()?.textures, &lock(&HDR_SCENE_PENDING), &lock(&HDR_SCENE_SUBMITTED), id)
}

/// One of the four textures the colour without the interface goes to
/// (the first of them, from `id` on, that no pending or submitted copy
/// still names), made like `target` in the swap chain's format (with
/// `ALLOW_RENDER_TARGET` when `render_target` is set for HDR10 replay);
/// `None` if `target` is no plain 2D texture of a format that is shown, or
/// all four are in use.
fn hudless_texture(target: &ID3D12Resource, id: u64, render_target: bool) -> Option<ID3D12Resource> {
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
        return None;
    };
    let size = [desc.Width as u32, desc.Height];
    let mut slot = lock(&HUD_TEXTURES);
    if slot
        .as_ref()
        .is_none_or(|t| t.size != size || t.format != format.0 || (render_target && !t.render_target))
    {
        let mut ours = desc;
        ours.Format = format;
        ours.Flags = if render_target { D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET } else { D3D12_RESOURCE_FLAG_NONE };
        ours.Alignment = 0;
        let textures = (0..4)
            .map(|_| crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_DEST))
            .collect::<Option<Vec<_>>>()?;
        let textures: [ID3D12Resource; 4] = textures.try_into().ok()?;
        *slot = Some(HudlessTextures { size, format: format.0, render_target, textures });
    }
    pick_free(&slot.as_ref()?.textures, &lock(&HUD_PENDING), &lock(&HUD_SUBMITTED), id)
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted (in submission order, before the present that follows it).
pub(crate) fn submitted(id: u64) {
    if id == 0 {
        return;
    }
    let mut pending = lock(&HUD_PENDING);
    let mut submitted = lock(&HUD_SUBMITTED);
    promote_entry(&mut pending, &mut submitted, id, 8);
}

/// A host list that recorded an unconsumed HDR linear scene snapshot `id`
/// (cross-list split between [`HDR_INTERFACE_COMPOSITE`] and
/// [`HDR_DISPLAY_OUTPUT`]) is submitted.
pub(crate) fn submitted_hdr_scene(id: u64) {
    if id == 0 {
        return;
    }
    let mut pending = lock(&HDR_SCENE_PENDING);
    let mut submitted = lock(&HDR_SCENE_SUBMITTED);
    promote_entry(&mut pending, &mut submitted, id, 8);
}

/// At a present of host texture `shown`: it is one the title presents
/// ([`SHOWN`]), and the first copy of it submitted since its last present,
/// if any, is the frame's colour without the interface. Called for every
/// present, frame generation or not: a copy is never left for a later
/// frame's present to take.
pub(crate) fn presented(shown: &ID3D12Resource) -> Option<ID3D12Resource> {
    let shown_addr = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Ordering::Relaxed) == shown_addr) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Ordering::Relaxed) as usize % SHOWN.len()].store(shown_addr, Ordering::Relaxed);
    }
    // Discard any unconsumed submitted HDR scene snapshots from this frame so
    // a frame without `HDR_DISPLAY_OUTPUT` cannot leak into a later frame.
    // (Unsubmitted `HDR_SCENE_PENDING` from pipelined recording is untouched.)
    lock(&HDR_SCENE_SUBMITTED).clear();
    let mut submitted = lock(&HUD_SUBMITTED);
    let first = submitted.iter().position(|c| c.target == shown_addr).map(|i| submitted.remove(i));
    submitted.retain(|c| c.target != shown_addr);
    if first.is_some() {
        HUD_COUNTS[HUD_TAGGED].fetch_add(1, Ordering::Relaxed);
    } else if wanted() {
        HUD_COUNTS[HUD_MISSING].fetch_add(1, Ordering::Relaxed);
    }
    // Every ten seconds: where the copies stand.
    static REPORT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut report = lock(&REPORT);
    let now = std::time::Instant::now();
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
    first.map(|c| c.texture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_sdr_and_hdr_pipelines() {
        assert_eq!(classify_hashes(INTERFACE_COMPOSITE), PipelineKind::SdrInterfaceComposite);
        assert_eq!(classify_hashes([INTERFACE_COMPOSITE[1], INTERFACE_COMPOSITE[0]]), PipelineKind::SdrInterfaceComposite);
        assert_eq!(classify_hashes(HDR_INTERFACE_COMPOSITE), PipelineKind::HdrInterfaceComposite);
        assert_eq!(classify_hashes([HDR_INTERFACE_COMPOSITE[1], HDR_INTERFACE_COMPOSITE[0]]), PipelineKind::HdrInterfaceComposite);
        assert_eq!(classify_hashes(HDR_DISPLAY_OUTPUT), PipelineKind::HdrDisplayOutput);
        assert_eq!(classify_hashes([HDR_DISPLAY_OUTPUT[1], HDR_DISPLAY_OUTPUT[0]]), PipelineKind::HdrDisplayOutput);
        assert_eq!(classify_hashes([HDR_INTERFACE_COMPOSITE[0]]), PipelineKind::Other);
        assert_eq!(classify_hashes([HDR_DISPLAY_OUTPUT[1]]), PipelineKind::Other);
        assert_eq!(classify_hashes([HDR_INTERFACE_COMPOSITE[0], HDR_DISPLAY_OUTPUT[1]]), PipelineKind::Other);
        assert_eq!(classify_hashes(["1111111111111111", "2222222222222222"]), PipelineKind::Other);
    }

    #[test]
    fn hdr_scene_same_list_capture_and_consume_deduplicates_multiple_ui_passes() {
        let (mut pending, mut submitted) = (Vec::new(), Vec::new());
        assert!(!hdr_scene_already_captured(&pending, &submitted, 0, 0x1000));
        pending.push(Entry { id: 1, target: 0x1000, texture: "clean_frame_1" });
        // Second UI pass on the same target in the same list must not overwrite the pre-UI snapshot.
        assert!(hdr_scene_already_captured(&pending, &submitted, 1, 0x1000));
        assert_eq!(take_hdr_scene_from(&mut pending, &mut submitted, 1, 0x1000), Some(("clean_frame_1", true)));
        assert!(pending.is_empty() && submitted.is_empty());
    }

    #[test]
    fn hdr_scene_cross_list_serial_and_concurrent_recording() {
        let mut pending = vec![Entry { id: 10, target: 0x2000, texture: "list_a_clean" }];
        let mut submitted = Vec::new();
        promote_entry(&mut pending, &mut submitted, 10, 8);
        assert!(pending.is_empty() && hdr_scene_already_captured(&pending, &submitted, 0, 0x2000));
        assert_eq!(take_hdr_scene_from(&mut pending, &mut submitted, 0, 0x2000), Some(("list_a_clean", false)));
        assert!(submitted.is_empty());

        // List B records before List A submits; late submit promotion is a clean no-op.
        pending.push(Entry { id: 11, target: 0x2000, texture: "list_a_concurrent" });
        assert_eq!(take_hdr_scene_from(&mut pending, &mut submitted, 0, 0x2000), Some(("list_a_concurrent", false)));
        promote_entry(&mut pending, &mut submitted, 11, 8);
        assert!(submitted.is_empty());
    }

    #[test]
    fn hdr_scene_pipelined_next_frame_list_still_captures() {
        let mut pending = vec![Entry { id: 20, target: 0x3000, texture: "frame_n" }];
        let mut submitted = Vec::new();
        assert!(!hdr_scene_already_captured(&pending, &submitted, 0, 0x3000));
        pending.push(Entry { id: 21, target: 0x3000, texture: "frame_n_plus_1" });
        assert_eq!(take_hdr_scene_from(&mut pending, &mut submitted, 20, 0x3000), Some(("frame_n", true)));
        assert_eq!(take_hdr_scene_from(&mut pending, &mut submitted, 21, 0x3000), Some(("frame_n_plus_1", true)));
    }

    #[test]
    fn patch_hdr_table_words_swaps_only_t257_and_pads_short_tables() {
        assert_eq!(patch_hdr_table_words(&[100, 101, 102, 103, 104], 5, 999, 777), vec![100, 101, 777, 103, 104]);
        assert_eq!(patch_hdr_table_words(&[100], 5, 999, 777), vec![100, 999, 777, 999, 999]);
    }
}
