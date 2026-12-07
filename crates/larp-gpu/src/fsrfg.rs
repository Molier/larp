//! AMD FSR frame generation: the second of [`crate::dlssfg`]'s two
//! generators, through AMD's runtime ([`crate::ffx`]), which runs the newest
//! version the card has (FSR 4's frame generation on the cards that have
//! it, else FSR 3.1's frame interpolation). It generates one frame to each
//! of the title's.
//!
//! It is driven by hand (`frame-interpolation-api.md`, "Dispatch frame
//! generation"): AMD's replacement swap chain is not made, since
//! [`crate::dlssfg`] shows and paces the pictures itself. The configuration
//! and the preparation name `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`
//! (the generation has no flags), which keeps the
//! context off the swap chain, as AMD's sample does where it has no
//! replacement swap chain (`fsrapirendermodule.cpp`).
//!
//! A frame of the title's is given to it by three calls, in the order FSR 4
//! requires (`frame-interpolation-ml.md`, "Call order"), all recorded at the
//! title's present on [`crate::dlssfg`]'s list, on the graphics queue
//! (no asynchronous work): the configuration; the preparation, with the
//! frame's depth, motion vectors, jitter and camera, as the title gives
//! them to its own FidelityFX upscaler; and the generation, with the
//! title's picture in and the frame before it out. The three name one
//! frame number, one more than the last frame's: any other step, or a
//! reset, starts the generation anew.
//!
//! The context is not thread-safe (`frame-interpolation-api.md`, "Thread
//! safety"): it is made, used and destroyed under [`crate::dlssfg`]'s lock
//! of its presenting side.
//!
//! DittoSR's frame generation is the same three calls on its runtime
//! ([`ffx::Library::Ditto`]), which makes a context of its own (no
//! swap chain) and answers its preparation and generation with its warp.
//! It takes FSR 3.1's preparation (`ffxDispatchDescFrameGenerationPrepare`),
//! not FSR 4's second one: the first's fields are the start of the second's,
//! so the same description is passed with the first's type, and the camera's
//! axes after them are not read.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_TYPELESS, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::core::Interface;

use crate::ffx::{self, Header, OK, Resource};
use crate::fsrfg_hdr;

/// `FfxApiCreateContextFramegenerationFlags`.
const MOTION_VECTORS_AT_OUTPUT: u32 = 1 << 1;
const MOTION_VECTORS_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
const HIGH_DYNAMIC_RANGE: u32 = 1 << 5;

/// `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`.
const NO_SWAP_CHAIN: u32 = 1 << 3;

/// `FFX_FRAMEGENERATION_VERSION`: the headers these descriptions are from
/// (4.0.2).
const HEADERS_VERSION: u32 = make_version(4, 0, 2);

/// `FFX_FRAMEGENERATION_MAKE_VERSION`.
const fn make_version(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 22) | (minor << 12) | patch
}

/// The version to name in `ffxCreateContextDescFrameGenerationVersion`
/// ([`negotiate`] of the versions the runtime offers), or why there is none.
///
/// A provider refuses a context that names a version it does not offer, with
/// `FFX_API_RETURN_ERROR_PARAMETER`: under Proton, GE-Proton's FSR 4 driver
/// shim (`amdxcffx64`) offers frame generation 4.0.1 while these headers are
/// 4.0.2, and every context was refused. 4.0.2 changed no description used
/// here (SDK 2.4.0: "refactoring and stability improvements"), so naming an
/// older offered version is safe. DittoSR answers no version query and keeps
/// our headers' version.
fn header_version(library: ffx::Library) -> Result<u32, String> {
    if library != ffx::Library::Amd {
        return Ok(HEADERS_VERSION);
    }
    let offered = ffx::versions(library, ffx::CREATE_FRAMEGENERATION);
    negotiate(offered.iter().map(|(_, name)| name.as_str()))
}

/// Of the runtime's offered versions (named like `4.0.1 *`; in any order),
/// the newest not newer than our headers: never a version it does not offer.
///
/// - The query answered nothing usable (no version, or none parses): our
///   headers' version, for providers that do not implement the query.
/// - It offers versions, none of them ours or older: no version can be named
///   that it supports, so there is no context (frame generation stays off,
///   the caller says why). Names that do not parse are left out when others
///   do: naming a version for them would be a guess.
fn negotiate<'a>(offered: impl IntoIterator<Item = &'a str>) -> Result<u32, String> {
    let parsed: Vec<u32> = offered.into_iter().filter_map(parse_version).collect();
    if parsed.is_empty() {
        return Ok(HEADERS_VERSION);
    }
    parsed.iter().copied().filter(|&v| v <= HEADERS_VERSION).max().ok_or_else(|| {
        let list: Vec<String> = parsed.iter().map(|&v| version_name(v)).collect();
        format!(
            "the runtime offers frame generation {} only, all newer than our headers' {}; no version it supports can be named",
            list.join(", "),
            version_name(HEADERS_VERSION)
        )
    })
}

/// `major.minor.patch` of a [`make_version`] value.
fn version_name(v: u32) -> String {
    format!("{}.{}.{}", v >> 22, (v >> 12) & 0x3ff, v & 0xfff)
}

/// `"4.0.1 *"` (or `"4.0.1"`) as [`make_version`] packs it: exactly three
/// numbers. `None` for anything else (`"4.0"`, `"4.0.1-rc"`, `"4.0.1*"`,
/// `"4.0.1.7"`), so no name is read as a version the runtime does not mean.
fn parse_version(name: &str) -> Option<u32> {
    let mut parts = name.split_whitespace().next()?.split('.').map(|p| p.parse::<u32>().ok());
    let (major, minor, patch) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() {
        return None;
    }
    (major < 1024 && minor < 1024 && patch < 4096).then(|| make_version(major, minor, patch))
}

#[test]
fn versions_are_named_as_the_runtime_names_them() {
    assert_eq!(HEADERS_VERSION, (4 << 22) | 2);
    assert_eq!(parse_version("4.0.1 *"), Some(make_version(4, 0, 1)));
    assert_eq!(parse_version("3.1.6"), Some(make_version(3, 1, 6)));
    assert_eq!(parse_version("?"), None);
    for odd in ["4.0", "4", "4.0.2-rc", "4.0.1-beta *", "4.0.1*", "4.0.x", "4.0.1.7", ""] {
        assert_eq!(parse_version(odd), None, "{odd:?}");
    }
    assert!(parse_version("4.0.1 *").unwrap() < HEADERS_VERSION);
}

#[test]
fn the_newest_offered_version_not_newer_than_our_headers_is_named() {
    let v = make_version;
    // GE-Proton's FSR 4 driver shim: 4.0.1 only.
    assert_eq!(negotiate(["4.0.1 *"]), Ok(v(4, 0, 1)));
    // Our headers' version offered, alone or among newer ones.
    assert_eq!(negotiate(["4.0.2 *", "4.0.1"]), Ok(HEADERS_VERSION));
    assert_eq!(negotiate(["5.0.0 *", "4.0.2", "4.0.1"]), Ok(HEADERS_VERSION));
    // In any order: the newest offered that is not newer than ours.
    assert_eq!(negotiate(["4.0.1", "4.0.2"]), Ok(HEADERS_VERSION));
    assert_eq!(negotiate(["4.0.1", "5.0.0", "4.0.0"]), Ok(v(4, 0, 1)));
    // Newer versions offered, ours not: the newest older one offered.
    assert_eq!(negotiate(["5.0.0 *", "4.0.1"]), Ok(v(4, 0, 1)));
    assert_eq!(negotiate(["5.0.0 *", "?", "3.1.6"]), Ok(v(3, 1, 6)));
    // The query answered nothing usable: our headers' version.
    assert_eq!(negotiate([] as [&str; 0]), Ok(HEADERS_VERSION));
    assert_eq!(negotiate(["?", ""]), Ok(HEADERS_VERSION));
}

#[test]
fn a_runtime_offering_only_newer_versions_gets_no_unoffered_version() {
    for offered in [&["5.0.0 *"][..], &["5.1.0 *", "5.0.0"], &["4.0.3 *", "?"]] {
        let named = negotiate(offered.iter().copied());
        assert!(named.is_err(), "{offered:?} named {named:?}, which it does not offer");
        let why = named.unwrap_err();
        assert!(why.contains(offered[0].split_whitespace().next().unwrap()) && why.contains("4.0.2"), "{why}");
    }
}

#[test]
fn a_named_version_is_always_one_the_runtime_offers() {
    let cases: &[&[&str]] = &[
        &["4.0.1 *"],
        &["4.0.2 *", "4.0.1"],
        &["5.0.0 *", "4.0.2", "4.0.1"],
        &["5.0.0 *", "4.0.1"],
        &["5.0.0 *", "?", "3.1.6"],
        &["5.0.0 *"],
        &["4.0.3 *", "?"],
        &["4.0.2-rc *"],
        &["4.0.1*"],
        &["4.0.1.7", "4.0.0"],
        &["4.0.1", "4.0.2"],
    ];
    for offered in cases {
        let parsed: Vec<u32> = offered.iter().filter_map(|n| parse_version(n)).collect();
        match negotiate(offered.iter().copied()) {
            // Nothing usable answered: the headers' fallback, and only then.
            Ok(named) if parsed.is_empty() => assert_eq!(named, HEADERS_VERSION, "{offered:?}"),
            Ok(named) => assert!(
                parsed.contains(&named),
                "{offered:?} named {}, which it does not offer",
                version_name(named)
            ),
            // Refused only when versions are offered and all are newer.
            Err(_) => assert!(!parsed.is_empty() && parsed.iter().all(|&o| o > HEADERS_VERSION), "{offered:?}"),
        }
    }
}

/// `FfxApiBackbufferTransferFunction`.
const TRANSFER_SRGB: u32 = 0;
const TRANSFER_PQ: u32 = 1;
const TRANSFER_SCRGB: u32 = 2;

/// `ffxCreateContextDescFrameGeneration`.
#[repr(C)]
struct CreateDesc {
    header: Header,
    flags: u32,
    display: [u32; 2],
    max_render: [u32; 2],
    format: u32,
}

/// `ffxCreateContextDescFrameGenerationVersion`.
#[repr(C)]
struct CreateVersion {
    header: Header,
    version: u32,
}

/// `ffxOverrideVersion`.
#[repr(C)]
struct OverrideVersion {
    header: Header,
    id: u64,
}

/// The version id `LARP_FSR_FG_VERSION` asks for (`3.1`, `4.0`, `3.1.6`: the first version
/// the runtime offers whose name holds it), if it names one the card has. `None`: the
/// runtime picks the newest, as without the switch.
fn pinned_version(library: ffx::Library) -> Option<(u64, String)> {
    static PINNED: std::sync::OnceLock<Option<(u64, String)>> = std::sync::OnceLock::new();
    PINNED
        .get_or_init(|| {
            let asked = std::env::var("LARP_FSR_FG_VERSION").ok()?.trim().to_owned();
            if asked.is_empty() || asked.eq_ignore_ascii_case("default") {
                return None;
            }
            let offered = ffx::versions(library, ffx::CREATE_FRAMEGENERATION);
            let found = offered.iter().find(|(_, name)| name.contains(asked.as_str())).cloned();
            match &found {
                Some((_, name)) => tracing::info!(asked, version = %name, "FSR frame generation: version pinned by LARP_FSR_FG_VERSION"),
                None => tracing::warn!(
                    asked,
                    offered = ?offered.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(),
                    "FSR frame generation: LARP_FSR_FG_VERSION names no version the card offers; the newest is taken"
                ),
            }
            found
        })
        .clone()
}

/// `ffxConfigureDescFrameGeneration`.
#[repr(C)]
struct Configure {
    header: Header,
    swap_chain: *mut c_void,
    present_callback: *const c_void,
    present_callback_context: *mut c_void,
    generation_callback: *const c_void,
    generation_callback_context: *mut c_void,
    enabled: bool,
    allow_async: bool,
    hudless: Resource,
    flags: u32,
    only_generated: bool,
    rect: [i32; 4],
    frame: u64,
}

/// `ffxDispatchDescFrameGenerationPrepareV2`.
#[repr(C)]
struct Prepare {
    header: Header,
    frame: u64,
    flags: u32,
    list: *mut c_void,
    render: [u32; 2],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    frame_ms: f32,
    reset: bool,
    near: f32,
    far: f32,
    fov: f32,
    meters: f32,
    depth: Resource,
    vectors: Resource,
    position: [f32; 3],
    up: [f32; 3],
    right: [f32; 3],
    forward: [f32; 3],
}

/// `ffxDispatchDescFrameGeneration`.
#[repr(C)]
struct Generate {
    header: Header,
    list: *mut c_void,
    picture: Resource,
    outputs: [Resource; 4],
    count: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    frame: u64,
}

/// `FfxApiEffectMemoryUsage` and `ffxQueryDescFrameGenerationGetGPUMemoryUsage`.
#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    total: u64,
    aliasable: u64,
}

#[repr(C)]
struct MemoryQuery {
    header: Header,
    usage: *mut MemoryUsage,
}

// The headers' layouts on x64.
const _: () = {
    assert!(std::mem::size_of::<Resource>() == 48);
    assert!(std::mem::size_of::<CreateDesc>() == 40);
    assert!(std::mem::size_of::<Configure>() == 144);
    assert!(std::mem::size_of::<Prepare>() == 232);
    assert!(std::mem::size_of::<Generate>() == 312);
};

/// The context's creation flags for these inputs and pictures; a context
/// is made again when they change.
pub(crate) fn flags(
    depth_inverted: bool,
    vectors_jittered: bool,
    vectors_at_output: bool,
    picture: DXGI_FORMAT,
    space: u32,
) -> u32 {
    flags_with(
        depth_inverted,
        vectors_jittered,
        vectors_at_output,
        picture,
        crate::hdr::active() && crate::hdr::space_is_full_pq(space),
    )
}

fn flags_with(
    depth_inverted: bool,
    vectors_jittered: bool,
    vectors_at_output: bool,
    picture: DXGI_FORMAT,
    hdr_pq: bool,
) -> u32 {
    let mut flags = 0;
    for (on, flag) in [
        (depth_inverted, DEPTH_INVERTED),
        (vectors_jittered, MOTION_VECTORS_JITTERED),
        (vectors_at_output, MOTION_VECTORS_AT_OUTPUT),
        (transfer_with(picture, hdr_pq, [0.01, 1000.0]).0, HIGH_DYNAMIC_RANGE),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// Whether a picture of this format, presented by the title in the colour
/// space `space` (`DXGI_COLOR_SPACE_TYPE`), is high dynamic range, with the
/// transfer function and the luminance range (least, most, in nits) the
/// generation is told for it. A half-float picture is linear scRGB; under
/// HDR output (`crate::hdr`) the title's 10-bit picture is ST 2084, with the
/// display's `[min, max]` luminance range (`crate::hdr::pq_luminance_range`).
/// A studio range one is not told as that: the generation has no word for its range.
fn transfer(picture: DXGI_FORMAT, space: u32) -> (bool, u32, [f32; 2]) {
    transfer_with(
        picture,
        crate::hdr::active() && crate::hdr::space_is_full_pq(space),
        crate::hdr::pq_luminance_range(),
    )
}

fn transfer_with(picture: DXGI_FORMAT, hdr_pq: bool, pq_luminance: [f32; 2]) -> (bool, u32, [f32; 2]) {
    if picture == DXGI_FORMAT_R16G16B16A16_FLOAT {
        // scRGB's 1.0 is 80 nits: a range of 0 to 80 leaves its values
        // as they are in the runtime's linear colour.
        (true, TRANSFER_SCRGB, [0.0, 80.0])
    } else if (picture == DXGI_FORMAT_R10G10B10A2_UNORM || picture == DXGI_FORMAT_R10G10B10A2_TYPELESS) && hdr_pq {
        (true, TRANSFER_PQ, pq_luminance)
    } else {
        (false, TRANSFER_SRGB, [0.0, 0.0])
    }
}

/// Controls the HDR10 PQ -> scRGB bridge (`LARP_FSR_FG_HDR_BRIDGE`):
/// - `auto` (default): try direct `R10G10B10A2_UNORM` PQ context creation first,
///   and fall back to the `fsrfg_hdr` scRGB bridge only if the provider refuses it.
/// - `0`/`off`/`false`/`no`: direct PQ only (never bridge).
/// - `1`/`on`/`true`/`yes`: always use the scRGB bridge for HDR10 PQ.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BridgePolicy {
    Auto,
    Never,
    Force,
}

fn bridge_policy() -> BridgePolicy {
    static POLICY: std::sync::OnceLock<BridgePolicy> = std::sync::OnceLock::new();
    *POLICY.get_or_init(|| {
        let Some(v) = std::env::var_os("LARP_FSR_FG_HDR_BRIDGE") else {
            return BridgePolicy::Auto;
        };
        match v.to_string_lossy().trim().to_ascii_lowercase().as_str() {
            "" | "auto" => BridgePolicy::Auto,
            "0" | "off" | "false" | "no" => BridgePolicy::Never,
            "1" | "on" | "true" | "yes" => BridgePolicy::Force,
            other => {
                tracing::warn!(value = other, "FSR frame generation: LARP_FSR_FG_HDR_BRIDGE not recognized; using auto");
                BridgePolicy::Auto
            }
        }
    })
}

/// A frame generation context of the runtime's.
pub(crate) struct Context {
    /// The runtime that made it.
    library: ffx::Library,
    handle: ffx::Context,
    /// The number of the next frame given to it.
    next: AtomicU64,
    /// The version the runtime runs for it, as it names it.
    pub(crate) provider: String,
    /// The card memory it took, in bytes (0: not said).
    pub(crate) memory: u64,
    /// The context runs on an `R16G16B16A16_FLOAT` scRGB surface of our
    /// own instead of the title's `R10G10B10A2_UNORM` PQ one
    /// (`crate::fsrfg_hdr`): the provider we have refuses the latter
    /// with the high-dynamic-range flag set (`FFX_API_RETURN_ERROR_PARAMETER`,
    /// seen at world load; `docs/private/current-handoff.md`).
    bridge: bool,
}

// SAFETY: the runtime's handle, used under [`crate::dlssfg`]'s lock.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        let Some(api) = ffx::api(self.library) else { return };
        // Every list of ours that named the context has run (as for NGX's
        // feature, `crate::dlssfg`). The SDK's shutdown configures the
        // context off first to flush its replacement swap chain's work,
        // which there is none of here.
        // SAFETY: a context the runtime made.
        let result = unsafe { (api.destroy)(&mut self.handle, std::ptr::null()) };
        if result != OK {
            tracing::warn!(result, generator = self.library.name(), "frame generation: the context could not be destroyed");
        }
    }
}

/// What one generation is given.
pub(crate) struct Frame<'a> {
    /// The swap chain the pictures are shown on.
    pub swap_chain: *mut c_void,
    /// Our copies of the frame's depth and motion vectors, in the state of
    /// a shader's read outside the pixel stage.
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    /// The title's picture, in the same state; and the generated one's
    /// texture, in the state of unordered access. Each is left as it was.
    pub picture: &'a ID3D12Resource,
    pub output: &'a ID3D12Resource,
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
    /// The colour space the title presents the picture in
    /// (`DXGI_COLOR_SPACE_TYPE`).
    pub space: u32,
    pub render: [u32; 2],
    /// As the title gives them to its upscaler: jitter in render pixels,
    /// the motion vectors' scale to pixels, the two plane distances in its
    /// order and the vertical field of view in radians.
    pub jitter: [f32; 2],
    pub vectors_scale: [f32; 2],
    pub planes: [f32; 2],
    pub fov: f32,
    pub frame_ms: f32,
    pub reset: bool,
    /// The camera in the world: its position and its unit axes.
    pub position: [f32; 3],
    pub up: [f32; 3],
    pub right: [f32; 3],
    pub forward: [f32; 3],
    /// The colour without the interface (`crate::hudless`), read by the
    /// configuration; none: the input stays empty.
    pub hudless: Option<&'a ID3D12Resource>,
}

impl Context {
    /// The runtime that made it.
    pub(crate) fn library(&self) -> ffx::Library {
        self.library
    }

    /// A context for pictures of `size` and `format`, from inputs of
    /// `render` at most, with creation `flags` ([`flags`]).
    pub(crate) fn make(
        library: ffx::Library,
        size: [u32; 2],
        format: DXGI_FORMAT,
        render: [u32; 2],
        flags: u32,
    ) -> Result<Context, String> {
        let api = ffx::api(library).ok_or("no FidelityFX runtime")?;
        let named = header_version(library)?;
        if named != HEADERS_VERSION {
            tracing::info!(
                named = version_name(named),
                headers = version_name(HEADERS_VERSION),
                "FSR frame generation: the runtime's version is older than our headers; the context names the runtime's"
            );
        }
        let can_bridge = (format == DXGI_FORMAT_R10G10B10A2_UNORM || format == DXGI_FORMAT_R10G10B10A2_TYPELESS)
            && flags & HIGH_DYNAMIC_RANGE != 0;
        let policy = bridge_policy();
        let mut bridge = can_bridge && policy == BridgePolicy::Force;
        // One creation, with the chain made anew for it: the negotiated version,
        // the pinned version if any (`LARP_FSR_FG_VERSION`), the backend.
        let create = |pin: Option<u64>, fmt: DXGI_FORMAT| -> Result<(u32, ffx::Context), String> {
            let mut backend = ffx::backend().ok_or("no host device")?;
            let mut over = OverrideVersion { header: Header { kind: ffx::OVERRIDE_VERSION, next: &mut backend.header }, id: pin.unwrap_or(0) };
            let after: *mut Header = if pin.is_some() { &mut over.header } else { &mut backend.header };
            let mut version = CreateVersion { header: Header { kind: ffx::CREATE_FRAMEGENERATION_VERSION, next: after }, version: named };
            let mut desc = CreateDesc {
                header: Header { kind: ffx::CREATE_FRAMEGENERATION, next: &mut version.header },
                flags,
                display: size,
                max_render: render,
                format: ffx::surface_format(fmt),
            };
            let mut handle: ffx::Context = std::ptr::null_mut();
            // SAFETY: a chain of descriptions that live until the call returns;
            // no allocation callbacks.
            let result = unsafe { (api.create)(&mut handle, &mut desc.header, std::ptr::null()) };
            Ok((result, handle))
        };
        // AMD's runtime only: DittoSR's answers no version query.
        let pinned = if matches!(library, ffx::Library::Amd) { pinned_version(library) } else { None };
        let try_create = |fmt: DXGI_FORMAT| -> Result<(u32, ffx::Context), String> {
            let (mut result, mut handle) = create(pinned.as_ref().map(|(id, _)| *id), fmt)?;
            if pinned.is_some() && (result != OK || handle.is_null()) {
                // The pin refused: the runtime's own pick, as without the switch.
                tracing::warn!(result, "FSR frame generation: the pinned version was refused; made with the newest instead");
                (result, handle) = create(None, fmt)?;
            }
            Ok((result, handle))
        };
        let initial_format = if bridge { DXGI_FORMAT_R16G16B16A16_FLOAT } else { format };
        let (mut result, mut handle) = try_create(initial_format)?;
        if (result != OK || handle.is_null()) && can_bridge && !bridge && policy == BridgePolicy::Auto {
            tracing::info!(
                result,
                format = format.0,
                "FSR frame generation: direct HDR10 PQ context refused; falling back to scRGB bridge (LARP_FSR_FG_HDR_BRIDGE)"
            );
            (result, handle) = try_create(DXGI_FORMAT_R16G16B16A16_FLOAT)?;
            if result == OK && !handle.is_null() {
                bridge = true;
            }
        }
        if result != OK || handle.is_null() {
            return Err(format!("the context could not be made (FidelityFX {result})"));
        }
        if can_bridge {
            tracing::info!(
                bridge,
                "FSR frame generation: HDR10 context mode (bridge=false: direct PQ; bridge=true: scRGB bridge)"
            );
        }
        // (DittoSR's own context answers no version query.)
        let provider = ffx::provider(library, &mut handle).unwrap_or_else(|| match library {
            ffx::Library::Amd => "?".to_owned(),
            ffx::Library::Ditto => "DittoSR".to_owned(),
        });
        let mut usage = MemoryUsage::default();
        let mut query = MemoryQuery { header: Header::new(ffx::QUERY_FRAMEGENERATION_GPU_MEMORY_USAGE), usage: &mut usage };
        // SAFETY: a context the runtime made; it writes the usage.
        let memory = if unsafe { (api.query)(&mut handle, &mut query.header) } == OK { usage.total } else { 0 };
        Ok(Context { library, handle, next: AtomicU64::new(0), provider, memory, bridge })
    }

    /// Records the generation of the frame before `f`'s picture on `list`;
    /// Err: the call that failed and its code.
    pub(crate) fn generate(&self, list: &ID3D12GraphicsCommandList, f: &Frame) -> Result<(), String> {
        let api = ffx::api(self.library).ok_or("no FidelityFX runtime")?;
        let frame = self.next.fetch_add(1, Relaxed);
        let rect = [0, 0, f.size[0] as i32, f.size[1] as i32];
        let mut handle = self.handle;
        // The context runs on our own scRGB surface instead of the
        // title's PQ one (`Context::make`'s note); decode into it ahead
        // of the dispatch below, and encode its generated picture back
        // into the title's real output after.
        let bridged = if self.bridge {
            fsrfg_hdr::textures(f.size).and_then(|(input, output)| {
                if !fsrfg_hdr::decode(list, f.picture, &input) {
                    return None;
                }
                // SAFETY: an open list; our texture, which this
                // module always leaves in the unordered-access
                // state outside this very call.
                unsafe {
                    list.ResourceBarrier(&[fsrfg_hdr::barrier(
                        &input,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    )]);
                }
                // When bridged to scRGB, HUDLessColor must match `backBufferFormat`
                // (`R16G16B16A16_FLOAT`; FFX rejects format mismatches).
                let bridged_hudless = f.hudless.and_then(|h| {
                    // SAFETY: a live resource.
                    let desc = unsafe { h.GetDesc() };
                    if (desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM || desc.Format == DXGI_FORMAT_R10G10B10A2_TYPELESS)
                        && [desc.Width as u32, desc.Height] == f.size
                    {
                        let dst = fsrfg_hdr::hudless_texture(f.size)?;
                        if !fsrfg_hdr::decode(list, h, &dst) {
                            return None;
                        }
                        // SAFETY: as above.
                        unsafe {
                            list.ResourceBarrier(&[fsrfg_hdr::barrier(
                                &dst,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                            )]);
                        }
                        Some(dst)
                    } else {
                        None
                    }
                });
                Some((input, output, bridged_hudless))
            })
        } else {
            None
        };
        let (picture, output_texture, format, hudless_resource) = match &bridged {
            Some((input, output, bridged_hudless)) => {
                let h = bridged_hudless.as_ref().or_else(|| {
                    f.hudless.filter(|t| {
                        // SAFETY: a live resource.
                        let d = unsafe { t.GetDesc() };
                        d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT && [d.Width as u32, d.Height] == f.size
                    })
                });
                (input, output, DXGI_FORMAT_R16G16B16A16_FLOAT, h)
            }
            None => (f.picture, f.output, f.format, f.hudless),
        };
        let configure = Configure {
            header: Header::new(ffx::CONFIGURE_FRAMEGENERATION),
            swap_chain: f.swap_chain,
            present_callback: std::ptr::null(),
            present_callback_context: std::ptr::null_mut(),
            generation_callback: std::ptr::null(),
            generation_callback_context: std::ptr::null_mut(),
            enabled: true,
            allow_async: false,
            hudless: hudless_resource.map_or(Resource::NONE, |t| ffx::resource(t, ffx::STATE_COMPUTE_READ)),
            flags: NO_SWAP_CHAIN,
            only_generated: false,
            rect,
            frame,
        };
        // SAFETY: a context the runtime made and a description that lives
        // until the call returns.
        let result = unsafe { (api.configure)(&mut handle, &configure.header) };
        if result != OK {
            return Err(format!("configuring returned FidelityFX {result}"));
        }
        let prepare = Prepare {
            header: Header::new(match self.library {
                ffx::Library::Amd => ffx::DISPATCH_FRAMEGENERATION_PREPARE_V2,
                // The first preparation's fields: the start of this one
                // (module comment).
                ffx::Library::Ditto => ffx::DISPATCH_FRAMEGENERATION_PREPARE,
            }),
            frame,
            flags: NO_SWAP_CHAIN,
            list: list.as_raw(),
            render: f.render,
            jitter: f.jitter,
            vectors_scale: f.vectors_scale.map(|v| if v == 0.0 { 1.0 } else { v }),
            frame_ms: f.frame_ms,
            reset: f.reset,
            near: f.planes[0],
            far: f.planes[1],
            fov: f.fov,
            // As AMD's sample: the runtime's own unit.
            meters: 0.0,
            depth: ffx::resource(f.depth, ffx::STATE_COMPUTE_READ),
            vectors: ffx::resource(f.vectors, ffx::STATE_COMPUTE_READ),
            position: f.position,
            up: f.up,
            right: f.right,
            forward: f.forward,
        };
        // SAFETY: as above; an open list of ours and live textures.
        let result = unsafe { (api.dispatch)(&mut handle, &prepare.header) };
        if result != OK {
            return Err(format!("the preparation returned FidelityFX {result}"));
        }
        let mut outputs = [Resource::NONE; 4];
        outputs[0] = ffx::resource(output_texture, ffx::STATE_UNORDERED_ACCESS);
        let (_, transfer, luminance) = transfer(format, f.space);
        let generate = Generate {
            header: Header::new(ffx::DISPATCH_FRAMEGENERATION),
            list: list.as_raw(),
            picture: ffx::resource(picture, ffx::STATE_COMPUTE_READ),
            outputs,
            count: 1,
            reset: f.reset,
            transfer,
            luminance,
            rect,
            frame,
        };
        // SAFETY: as above.
        let result = unsafe { (api.dispatch)(&mut handle, &generate.header) };
        if result != OK {
            return Err(format!("the generation returned FidelityFX {result}"));
        }
        if let Some((input, output, bridged_hudless)) = &bridged {
            // SAFETY: an open list; ours, left as the dispatch above
            // left them (the input(s) in the shader-read state this fn put
            // them in; the output, FidelityFX's own write, unordered
            // access): encode output into the title's real output, then
            // put each back to the state this module always keeps it in
            // between calls.
            unsafe {
                let mut barriers = vec![
                    fsrfg_hdr::barrier(input, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                    fsrfg_hdr::barrier(output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
                ];
                if let Some(h) = bridged_hudless {
                    barriers.push(fsrfg_hdr::barrier(
                        h,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ));
                }
                list.ResourceBarrier(&barriers);
            }
            fsrfg_hdr::encode(list, output, f.output);
            // SAFETY: as above: back to unordered access, as this
            // module always keeps it.
            unsafe {
                list.ResourceBarrier(&[fsrfg_hdr::barrier(
                    output,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                )]);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

    use super::*;

    #[test]
    fn fsrfg_hdr_flags_and_transfer_cover_sdr_pq_and_scrgb() {
        assert_eq!(flags_with(false, false, false, DXGI_FORMAT_R8G8B8A8_UNORM, false) & HIGH_DYNAMIC_RANGE, 0);
        assert_eq!(flags_with(false, false, false, DXGI_FORMAT_R10G10B10A2_UNORM, false) & HIGH_DYNAMIC_RANGE, 0);
        assert_ne!(flags_with(false, false, false, DXGI_FORMAT_R10G10B10A2_UNORM, true) & HIGH_DYNAMIC_RANGE, 0);
        assert_ne!(flags_with(false, false, false, DXGI_FORMAT_R16G16B16A16_FLOAT, false) & HIGH_DYNAMIC_RANGE, 0);

        assert_eq!(transfer_with(DXGI_FORMAT_R8G8B8A8_UNORM, true, [0.01, 1000.0]), (false, TRANSFER_SRGB, [0.0, 0.0]));
        assert_eq!(transfer_with(DXGI_FORMAT_R10G10B10A2_UNORM, false, [0.01, 1000.0]), (false, TRANSFER_SRGB, [0.0, 0.0]));
        assert_eq!(transfer_with(DXGI_FORMAT_R10G10B10A2_UNORM, true, [0.01, 1000.0]), (true, TRANSFER_PQ, [0.01, 1000.0]));
        assert_eq!(transfer_with(DXGI_FORMAT_R10G10B10A2_TYPELESS, true, [0.01, 1000.0]), (true, TRANSFER_PQ, [0.01, 1000.0]));
        assert_eq!(transfer_with(DXGI_FORMAT_R16G16B16A16_FLOAT, false, [0.01, 1000.0]), (true, TRANSFER_SCRGB, [0.0, 80.0]));
    }
}
