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
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
    ID3D12Resource,
};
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

/// Before a draw of `pipeline` into `target` alone (no depth), with frame
/// generation: if `target` is a texture the title presents ([`SHOWN`]) and
/// the draw is the title's hero composite ([`HERO_COMPOSITE`]), its
/// scissor is kept for the present ([`take_bars`]); if it is the title's
/// interface composite ([`INTERFACE_COMPOSITE`]; `triangle`: one triangle,
/// one instance), the target as it is now, the frame without the
/// interface, is copied into a texture of ours, recorded into `list` in
/// front of the draw; the present after the list's submission takes it as
/// the colour without the interface. One copy a list. Other pipelines
/// that draw into a presented texture are named in the log once each with
/// their shader hashes: the interface is in the copy if one of them draws
/// it before the composite, and the hashes say whether the composite's are
/// [`INTERFACE_COMPOSITE`]'s.
pub(crate) fn before_target_draw(
    list: &HostList,
    target: This,
    pipeline: &HostPipeline,
    triangle: bool,
    scissors: &[RECT],
) {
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
    let composite =
        triangle && INTERFACE_COMPOSITE.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash));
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
    let Some(copy) = hudless_texture(texture, id) else { return };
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
        ours.Flags = D3D12_RESOURCE_FLAG_NONE;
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
            bar_draws = take(HUD_BAR_DRAWS),
            bar_frames = take(HUD_BAR_FRAMES),
            "frame generation: hudless copies, last ten seconds"
        );
    }
    first.map(|c| c.texture)
}

#[cfg(test)]
mod tests {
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
