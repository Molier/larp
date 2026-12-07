//! A bridge for AMD's frame-generation provider under HDR10
//! (`crate::fsrfg`): the loader we have (FidelityFX frame generation
//! 4.0.1, the FSR 4 ML provider on cards that have it) answers
//! `FFX_API_RETURN_ERROR_PARAMETER` at context creation for a back
//! buffer of `R10G10B10A2_UNORM` (PQ, BT.2020) with
//! `FFX_FRAMEGENERATION_ENABLE_HIGH_DYNAMIC_RANGE` set, world load onward
//! (`docs/private/current-handoff.md`); the same provider takes
//! `R16G16B16A16_FLOAT` (linear scRGB) with that flag with no error - the
//! pre-existing branch of `crate::fsrfg::transfer` for the title's own
//! half-float picture. OptiScaler's FSR frame-generation wrapper
//! (`FfxApi_Dx12_FG.cpp`, MIT) and AMD's own samples run FSR frame
//! generation on an `R16G16B16A16_FLOAT` surface and convert PQ around
//! it when the game's swap chain is HDR10; this module does the same:
//! two tiny compute passes decode the title's PQ picture into linear
//! BT.709 scRGB ahead of generation and encode the generated picture
//! back into PQ after, the way `crate::sharpen`'s NIS pass runs outside
//! the title's root signature (ours; the title's state set again after
//! by its own next draw or dispatch). The PQ transfer function
//! (ST 2084, ITU-R BT.2100) and the BT.2020/BT.709 matrices are the
//! formulas `src/hdr/composite.hlsl` already carries for the panel
//! output pass; repeated here since this pass has its own, simpler root
//! signature (one input, one output, no title planes).

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// Two tiny compute entry points of the one shader: `t0` read, `u0`
/// written, no constants - the transform is fixed (ST 2084, BT.2020,
/// BT.709; `1.0` scRGB is 80 nits, as `crate::fsrfg::transfer`'s scRGB
/// branch already takes it).
const SHADER: &str = r#"
Texture2D<float4> src : register(t0);
RWTexture2D<float4> dst : register(u0);

// ST 2084 (ITU-R BT.2100), as src/hdr/composite.hlsl's PqToNits/NitsToPq.
static const float M1 = 0.1593017578125;
static const float M2 = 78.84375;
static const float C1 = 0.8359375;
static const float C2 = 18.8515625;
static const float C3 = 18.6875;

float3 PqToNits(float3 e) {
    float3 p = pow(max(e, 0.0), 1.0 / M2);
    float3 num = max(p - C1, 0.0);
    float3 den = max(C2 - C3 * p, 1e-6);
    return 10000.0 * pow(num / den, 1.0 / M1);
}

float3 NitsToPq(float3 nits) {
    float3 y = saturate(nits / 10000.0);
    float3 p = pow(y, M1);
    return pow((C1 + C2 * p) / (1.0 + C3 * p), M2);
}

// BT.2020 <-> BT.709 primaries (fixed matrices, as composite.hlsl's).
static const float3x3 BT2020_TO_BT709 = float3x3(
     1.6604910, -0.5876411, -0.0728499,
    -0.1245505,  1.1328999, -0.0083494,
    -0.0181508, -0.1005789,  1.1187297);
static const float3x3 BT709_TO_BT2020 = float3x3(
     0.6274040,  0.3292820,  0.0433136,
     0.0690970,  0.9195400,  0.0113612,
     0.0163916,  0.0880132,  0.8955950);

[numthreads(8, 8, 1)]
void pq_to_scrgb(uint3 id : SV_DispatchThreadID) {
    uint w, h;
    dst.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) { return; }
    float4 texel = src.Load(int3(id.xy, 0));
    float3 bt709_nits = mul(BT2020_TO_BT709, PqToNits(texel.rgb));
    dst[id.xy] = float4(bt709_nits / 80.0, texel.a);
}

[numthreads(8, 8, 1)]
void scrgb_to_pq(uint3 id : SV_DispatchThreadID) {
    uint w, h;
    dst.GetDimensions(w, h);
    if (id.x >= w || id.y >= h) { return; }
    float4 texel = src.Load(int3(id.xy, 0));
    float3 bt2020_nits = mul(BT709_TO_BT2020, max(texel.rgb, 0.0) * 80.0);
    dst[id.xy] = float4(NitsToPq(bt2020_nits), texel.a);
}
"#;

/// Views in our heap, used as a ring (`crate::sharpen::VIEWS`'s pattern):
/// a pass writes two (the input's shader view, the output's unordered
/// access view); up to three passes per frame (picture, hudless, output).
const VIEWS: u32 = 96;

struct Pass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    pq_to_scrgb: OnceLock<Option<ID3D12PipelineState>>,
    scrgb_to_pq: OnceLock<Option<ID3D12PipelineState>>,
    textures: Mutex<Option<([u32; 2], ID3D12Resource, ID3D12Resource)>>,
    hudless: Mutex<Option<([u32; 2], ID3D12Resource)>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        Pass::new(device)
            .map_err(|e| tracing::warn!(error = %e, "FSR frame generation: the HDR10 bridge's heap or root signature could not be made"))
            .ok()
    })
    .as_ref()
}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let range = |kind, at| D3D12_DESCRIPTOR_RANGE {
            RangeType: kind,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: at,
        };
        // t0, then u0.
        let ranges = [range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 0), range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1)];
        let params = [D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: ranges.len() as u32,
                    pDescriptorRanges: ranges.as_ptr(),
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        }];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 0,
            pStaticSamplers: std::ptr::null(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        // SAFETY: the description points at the live parameters and
        // ranges; the blob's bytes are used before it is dropped; plain
        // heap creation and queries.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            Ok(Pass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                root,
                pq_to_scrgb: OnceLock::new(),
                scrgb_to_pq: OnceLock::new(),
                textures: Mutex::new(None),
                hudless: Mutex::new(None),
            })
        }
    }

    fn pipeline(&self, device: &ID3D12Device, encode: bool) -> Option<&ID3D12PipelineState> {
        let (slot, entry) = if encode { (&self.scrgb_to_pq, c"scrgb_to_pq") } else { (&self.pq_to_scrgb, c"pq_to_scrgb") };
        slot.get_or_init(|| {
            self.make(device, entry)
                .map_err(|e| tracing::warn!(error = %e, entry = ?entry, "FSR frame generation: the HDR10 bridge's pipeline could not be made"))
                .ok()
        })
        .as_ref()
    }

    fn make(&self, device: &ID3D12Device, entry: &std::ffi::CStr) -> windows::core::Result<ID3D12PipelineState> {
        use windows::core::{PCSTR, s};
        let code = crate::host::compile(SHADER, PCSTR(entry.as_ptr().cast()), s!("cs_5_1"))?;
        // SAFETY: the description points at the live code and root
        // signature through the call.
        unsafe {
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            })
        }
    }

    /// One `R16G16B16A16_FLOAT` bridge texture for `size`, always kept in the
    /// unordered-access state outside `fsrfg::Context::generate`.
    fn make_texture(device: &ID3D12Device, size: [u32; 2], name: &str) -> Option<ID3D12Resource> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size[0]),
            Height: size[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            Alignment: 0,
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a texture, in the unordered access state
        // this module always keeps it in outside its own brief use of it.
        let result = unsafe {
            device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, None, &mut out)
        };
        match (result, out) {
            (Ok(()), Some(t)) => {
                crate::hostmem::committed(crate::hostmem::Pool::FrameGen, &heap, &t);
                Some(t)
            }
            (result, _) => {
                tracing::warn!(%name, size = format_args!("{}x{}", size[0], size[1]), error = ?result, "FSR frame generation: an HDR10 bridge texture could not be made");
                None
            }
        }
    }

    /// Our two textures for `size` (display pixels), `R16G16B16A16_FLOAT`,
    /// always kept in the unordered-access state outside the brief
    /// windows [`generate`] and [`encode`] transition them for: the one
    /// there is if it is already that size, else two new ones.
    fn textures(&self, device: &ID3D12Device, size: [u32; 2]) -> Option<(ID3D12Resource, ID3D12Resource)> {
        let mut made = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((s, input, output)) = made.as_ref() {
            if *s == size {
                return Some((input.clone(), output.clone()));
            }
        }
        let (input, output) = (Self::make_texture(device, size, "input")?, Self::make_texture(device, size, "output")?);
        *made = Some((size, input.clone(), output.clone()));
        Some((input, output))
    }

    /// Lazily allocated `R16G16B16A16_FLOAT` texture for decoding the PQ
    /// HUDless colour input into scRGB when the HDR10 bridge is active.
    fn hudless_texture(&self, device: &ID3D12Device, size: [u32; 2]) -> Option<ID3D12Resource> {
        let mut made = self.hudless.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((s, tex)) = made.as_ref()
            && *s == size
        {
            return Some(tex.clone());
        }
        let tex = Self::make_texture(device, size, "hudless")?;
        *made = Some((size, tex.clone()));
        Some(tex)
    }

    fn transition(resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: a borrowed pointer the barrier never releases.
                    pResource: unsafe { std::mem::transmute_copy(resource) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    /// Records the pass (`encode`: scRGB to PQ; else PQ to scRGB) of
    /// `src` (an SRV's state: `NON_PIXEL_SHADER_RESOURCE`) into `dst` (a
    /// UAV's: `UNORDERED_ACCESS`) on `list`.
    fn record(&self, device: &ID3D12Device, list: &ID3D12GraphicsCommandList, src: &ID3D12Resource, dst: &ID3D12Resource, encode: bool) -> bool {
        let Some(pipeline) = self.pipeline(device, encode) else { return false };
        // SAFETY: a live resource.
        let desc = unsafe { dst.GetDesc() };
        let (width, height) = (desc.Width as u32, desc.Height);
        let slot = self.next.fetch_add(1, Relaxed) % (VIEWS / 2) * 2;
        let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + ((slot + at) * self.step) as usize };
        // SAFETY: a live resource.
        let src_format = unsafe { src.GetDesc() }.Format;
        let read = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: src_format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
            },
        };
        let write = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: desc.Format,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
        };
        // SAFETY: an open list; slots of our heap; both resources, kept
        // alive by the caller through this call; our heap, root
        // signature and pipeline, live as long as the process.
        unsafe {
            device.CreateShaderResourceView(src, Some(&read), cpu(0));
            device.CreateUnorderedAccessView(dst, None::<&ID3D12Resource>, Some(&write), cpu(1));
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetComputeRootSignature(&self.root);
            list.SetPipelineState(pipeline);
            list.SetComputeRootDescriptorTable(0, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.gpu + u64::from(slot * self.step) });
            list.Dispatch(width.div_ceil(8), height.div_ceil(8), 1);
        }
        true
    }
}

/// The two textures (input: PQ to scRGB; output: scRGB to PQ) of `size`,
/// recreated when it changes.
pub(crate) fn textures(size: [u32; 2]) -> Option<(ID3D12Resource, ID3D12Resource)> {
    let host = crate::host::host()?;
    pass(&host.device)?.textures(&host.device, size)
}

/// Our scRGB texture for decoding a PQ HUDless colour texture of `size`.
pub(crate) fn hudless_texture(size: [u32; 2]) -> Option<ID3D12Resource> {
    let host = crate::host::host()?;
    pass(&host.device)?.hudless_texture(&host.device, size)
}

/// Records decoding `src` (the title's PQ picture, an SRV's state) into
/// `dst` (our scRGB input texture, a UAV's state) on `list`.
pub(crate) fn decode(list: &ID3D12GraphicsCommandList, src: &ID3D12Resource, dst: &ID3D12Resource) -> bool {
    let Some(host) = crate::host::host() else { return false };
    let Some(pass) = pass(&host.device) else { return false };
    pass.record(&host.device, list, src, dst, false)
}

/// Records encoding `src` (our scRGB output texture, after a transition
/// to an SRV's state) into `dst` (the generation's real output, a UAV's
/// state) on `list`.
pub(crate) fn encode(list: &ID3D12GraphicsCommandList, src: &ID3D12Resource, dst: &ID3D12Resource) -> bool {
    let Some(host) = crate::host::host() else { return false };
    let Some(pass) = pass(&host.device) else { return false };
    pass.record(&host.device, list, src, dst, true)
}

/// A transition barrier (`crate::fsrfg::Context::generate`'s bracketing
/// of the bridge textures around FidelityFX's own call, which they are
/// not; it issues no barrier for them itself).
pub(crate) fn barrier(resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    Pass::transition(resource, before, after)
}
