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
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_RENDER_TARGET_VIEW_DESC, D3D12_RENDER_TARGET_VIEW_DESC_0,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
    D3D12_RTV_DIMENSION_TEXTURE2D, D3D12_TEX2D_RTV, ID3D12Resource,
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

/// A copy of a presented texture taken in front of the interface composite.
struct Copied {
    id: u64,
    /// The host texture copied (its address).
    target: usize,
    texture: ID3D12Resource,
}

/// The copies recorded in lists not submitted yet, and those submitted and
/// not presented yet, in submission order.
static HUD_PENDING: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_SUBMITTED: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// The textures the copies go to in turn (a present reads one while later
/// lists may already be recorded), with their size and format.
struct HudlessTextures {
    size: [u32; 2],
    format: i32,
    textures: [ID3D12Resource; 4],
}

static HUD_TEXTURES: Mutex<Option<HudlessTextures>> = Mutex::new(None);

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
    let Some(copy) = hudless_texture(texture, id) else { return Seen::Composite };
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
    Seen::Composite
}

/// One of the four textures the colour without the interface is copied to
/// (the first of them, from `id` on, that no pending or submitted copy
/// still names), made like `target` in the swap chain's format; `None` if
/// `target` is no plain 2D texture of a format that is shown, or all four
/// are in use.
fn hudless_texture(target: &ID3D12Resource, id: u64) -> Option<ID3D12Resource> {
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
    if slot.as_ref().is_none_or(|t| t.size != size || t.format != format.0) {
        let mut ours = desc;
        ours.Format = format;
        // A target too: under HDR output the colour without the interface
        // is drawn into it ([`hdr_begin`]), not copied.
        ours.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        ours.Alignment = 0;
        let textures = (0..4)
            .map(|_| crate::dlssfg::texture(&ours, D3D12_RESOURCE_STATE_COPY_DEST))
            .collect::<Option<Vec<_>>>()?;
        let textures: [ID3D12Resource; 4] = textures.try_into().ok()?;
        *slot = Some(HudlessTextures { size, format: format.0, textures });
    }
    let textures = &slot.as_ref()?.textures;
    // A texture a copy still to be presented names is not written over.
    let pending = lock(&HUD_PENDING);
    let submitted = lock(&HUD_SUBMITTED);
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
    drop((pending, submitted));
    HUD_COUNTS[HUD_BUSY].fetch_add(1, Ordering::Relaxed);
    None
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted (in submission order, before the present that follows it).
pub(crate) fn submitted(id: u64) {
    if id == 0 {
        return;
    }
    let copied = {
        let mut pending = lock(&HUD_PENDING);
        let at = pending.iter().position(|c| c.id == id);
        at.map(|i| pending.swap_remove(i))
    };
    if let Some(copied) = copied {
        let mut submitted = lock(&HUD_SUBMITTED);
        if submitted.len() >= 8 {
            submitted.remove(0);
        }
        submitted.push(copied);
    }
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
    shown: usize,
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
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let ours = hudless_texture(texture, id)?;
    // SAFETY: a live texture.
    let ours_format = unsafe { ours.GetDesc() }.Format;
    if ours_format != format {
        hdr_refused(&format!("the pass writes format {} and the copies are {}", format.0, ours_format.0));
        return None;
    }
    let saved = saved_texture(&layer_copy.texture)?;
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
    Some(HdrRedraw { id, shown, texture: ours, layer: layer_copy, layout, saved, rtv })
}

/// After the redraw of [`hdr_begin`]: the layer given back what the title
/// left in it, ours back at rest, and the frame tagged with it.
pub(crate) fn hdr_end(list: &HostList, redraw: HdrRedraw) {
    let HdrRedraw { id, shown, texture, layer, layout, saved, .. } = redraw;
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
    let mut pending = lock(&HUD_PENDING);
    pending.retain(|c| id.saturating_sub(c.id) < 16);
    pending.push(Copied { id, target: shown, texture });
    drop(pending);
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

/// A copy of the HDR scene texture (title resource address, our texture)
/// taken right before [`HUD_IN_SCENE_HDR`] draws into it this frame: the
/// picture without the interface, for [`hdr2_begin`]. One at a time (the
/// title draws its interface once a frame); replaced, not accumulated.
static SCENE_SNAPSHOT: Mutex<Option<(usize, ID3D12Resource)>> = Mutex::new(None);

/// Textures kept at the HDR scene's own format (not the swap chain's,
/// unlike [`SAVED`]/[`hudless_texture`]): `slot` 0 for the pre-interface
/// snapshot, 1 for the title's own content saved across [`hdr2_begin`]'s
/// swap. By (width, height, format); one of each at a time.
static SCENE_COPIES: [Mutex<Option<(u32, u32, i32, ID3D12Resource)>>; 2] = [const { Mutex::new(None) }; 2];

fn scene_copy_texture(source: &ID3D12Resource, slot: usize) -> Option<ID3D12Resource> {
    // SAFETY: a live texture.
    let desc = unsafe { source.GetDesc() };
    let key = (desc.Width as u32, desc.Height, desc.Format.0);
    let mut cell = lock(&SCENE_COPIES[slot]);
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

/// Before a draw of `pipeline` into `target` alone (no depth): if `target`
/// is the HDR scene texture and the draw is the title's interface compositor
/// ([`HUD_IN_SCENE_HDR`]; `triangle`: one triangle, one instance) while the
/// HDR capture is on ([`hdr_wanted`]) and [`hdr_output_layer`] has no layer
/// to work with (the usual case for this title): the target's current
/// content is copied into one of ours, recorded into `list` in front of the
/// draw, kept until [`hdr2_begin`] at the title's HDR output pass or the
/// next frame's own snapshot, whichever is first.
pub(crate) fn before_scene_hud_draw(list: &HostList, target: This, pipeline: &HostPipeline, triangle: bool) {
    if !triangle || !hdr_wanted() {
        return;
    }
    if !HUD_IN_SCENE_HDR.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash)) {
        return;
    }
    let Some(texture) = crate::resource::host_copy(target) else { return };
    let Some(copy) = scene_copy_texture(&texture.texture, 0) else { return };
    let Some(layout) = list.layout_now(&texture) else {
        hdr_refused("the HDR scene texture has more than one subresource (LARP_FG_HUDLESS_HDR scene path)");
        return;
    };
    let [to, back] =
        crate::barriers::around(&texture.texture, crate::barriers::WHOLE, layout, crate::barriers::ACCESS_COPY_SOURCE);
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
    // SAFETY: an open list; the scene in a copy-source layout here; ours a
    // copy's destination, of the scene's own size and format.
    unsafe { list.list.CopyResource(&copy, &texture.texture) };
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(&copy);
    *lock(&SCENE_SNAPSHOT) = Some((target as usize, copy));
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
    shown: usize,
    texture: ID3D12Resource,
    scene: ID3D12Resource,
    scene_layout: u32,
    scene_saved: ID3D12Resource,
    /// Our target view of `texture`, for the redraw.
    pub(crate) rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
}

/// Right after the title's HDR output pass into presented title texture
/// `target` (format `format` by its view), reading HDR scene texture
/// `scene`: if [`before_scene_hud_draw`] saved a copy of `scene` from before
/// the interface this frame, the scene is saved as the title left it (with
/// the interface) and put back to that copy, a hudless texture of ours is
/// readied as the only target ([`Hdr2Redraw::rtv`]) for the caller to draw
/// the same draw again into (same pipeline, same root arguments: the scene
/// view it reads is the same descriptor, now naming our swapped-in
/// content), then [`hdr2_end`] puts the scene back as the title left it.
/// `None`: nothing recorded (no snapshot this frame, or a mismatch).
pub(crate) fn hdr2_begin(list: &HostList, target: This, format: DXGI_FORMAT, scene: This) -> Option<Hdr2Redraw> {
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let host = crate::host::host()?;
    let texture = crate::resource::host_resource(target)?;
    let shown = texture.as_raw() as usize;
    let scene_copy = crate::resource::host_copy(scene)?;
    let pre_hud = {
        let snap = lock(&SCENE_SNAPSHOT);
        match snap.as_ref() {
            Some((addr, copy)) if *addr == scene as usize => copy.clone(),
            _ => {
                drop(snap);
                hdr_refused(
                    "no snapshot of the HDR scene texture was taken before its interface draw this frame \
                     (LARP_FG_HUDLESS_HDR scene path)",
                );
                return None;
            }
        }
    };
    let Some(layout) = list.layout_now(&scene_copy) else {
        hdr_refused("the HDR scene texture has more than one subresource at the output pass");
        return None;
    };
    let scene_texture = scene_copy.texture.clone();
    let scene_saved = scene_copy_texture(&scene_texture, 1)?;
    let id = HUD_NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let ours = hudless_texture(texture, id)?;
    // (`texture` is `&ID3D12Resource`, as `hudless_texture` wants.)
    // SAFETY: a live texture.
    let ours_format = unsafe { ours.GetDesc() }.Format;
    if ours_format != format {
        hdr_refused(&format!("the pass writes format {} and the copies are {}", format.0, ours_format.0));
        return None;
    }
    let l = &list.list;
    let whole = crate::barriers::WHOLE;
    use crate::barriers::{ACCESS_COPY_DEST, ACCESS_COPY_SOURCE, around, record_textures};
    let [to_read, read_back] = around(&scene_texture, whole, layout, ACCESS_COPY_SOURCE);
    let [to_write, write_back] = around(&scene_texture, whole, layout, ACCESS_COPY_DEST);
    // SAFETY: an open list; the scene in `layout` here (the list's own
    // record of it), taken to each use's layout and back; ours at rest as
    // copies' destinations.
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
    Some(Hdr2Redraw { id, shown, texture: ours, scene: scene_texture, scene_layout: layout, scene_saved, rtv })
}

/// After the redraw of [`hdr2_begin`]: the HDR scene texture given back what
/// the title left in it, the frame tagged with the hudless texture, and the
/// snapshot cleared (one use; [`before_scene_hud_draw`] makes the next).
pub(crate) fn hdr2_end(list: &HostList, redraw: Hdr2Redraw) {
    let Hdr2Redraw { id, shown, texture, scene, scene_layout, scene_saved, .. } = redraw;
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
    *lock(&SCENE_SNAPSHOT) = None;
    let mut pending = lock(&HUD_PENDING);
    pending.retain(|c| id.saturating_sub(c.id) < 16);
    pending.push(Copied { id, target: shown, texture });
    drop(pending);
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
