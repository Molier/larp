//! DualSense 4-channel USB actuator audio haptics: hooks the title's `PadHaptics`
//! software submix (`base + 0x4e59960`) and plays its stereo haptics audio on
//! channels 3 and 4 of the DualSense's 4-channel 48 kHz USB WASAPI endpoint.
//!
//! DualSense-only (automatically pauses when a DualShock 4 is the active controller).
//! Environment switches (`LARP_*`, falling back to `VICTORY_*`):
//! - `LARP_HAPTICS_GAIN_DB`: gain in dB (default `8.0`).
//! - `LARP_HAPTICS_LOG=1`: log first frame and periodic haptics stats.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use crate::sony_pad::{self, PadKind};

const OUTPUT_STEP: usize = 0x4e5_9960;
const OUTPUT_PROLOGUE: [u8; 17] = [
    0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00,
    0x48, 0x8b, 0xb1, 0xb0, 0x07, 0x00, 0x00,
];
const OUTPUT_UNWIND: [u8; 16] = [
    0x01, 0x0a, 0x05, 0x00, 0x0a, 0x01, 0x14, 0x00,
    0x03, 0x30, 0x02, 0x70, 0x01, 0x60, 0x00, 0x00,
];
const MANAGER: usize = 0xa92_4088;
const PAD_HAPTICS_ID: usize = 0xaa3_6944;
const GROUP_COUNT: usize = 0x14;
const GROUPS: usize = 0x18;
const GROUP_SIZE: usize = 0x820;
const GROUP_BUFFERS: usize = 0x670;
const GROUP_CHANNELS: usize = 0x7d0;

const FRAME: usize = 256;
const RATE: u32 = 48_000;
const RING: usize = 4096;
const BACKLOG: usize = 2048;
const DEFAULT_GAIN_DB: f32 = 8.0;

static IMAGE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static LOG: AtomicBool = AtomicBool::new(false);
static DESCRIBED: AtomicBool = AtomicBool::new(false);
static GAIN: AtomicU32 = AtomicU32::new(0);

struct Ring {
    data: Box<[[f32; 2]]>,
    start: usize,
    len: usize,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self {
            data: vec![[0.0; 2]; capacity].into_boxed_slice(),
            start: 0,
            len: 0,
        }
    }

    fn push(&mut self, left: &[f32], right: &[f32]) {
        let cap = self.data.len();
        for (&l, &r) in left.iter().zip(right) {
            if self.len == cap {
                self.start = (self.start + 1) % cap;
                self.len -= 1;
            }
            self.data[(self.start + self.len) % cap] = [l, r];
            self.len += 1;
        }
    }

    fn pop_into(&mut self, out: &mut [[f32; 2]]) -> usize {
        let n = out.len().min(self.len);
        let cap = self.data.len();
        for (i, o) in out[..n].iter_mut().enumerate() {
            *o = self.data[(self.start + i) % cap];
        }
        self.start = (self.start + n) % cap;
        self.len -= n;
        n
    }

    fn trim(&mut self, max: usize) {
        if self.len > max {
            let extra = self.len - max;
            self.start = (self.start + extra) % self.data.len();
            self.len = max;
        }
    }

    fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }
}

static RING_STATE: Mutex<Option<Ring>> = Mutex::new(None);

fn gain_from_env() -> f32 {
    let db = std::env::var("LARP_HAPTICS_GAIN_DB")
        .ok()
        .or_else(|| std::env::var("VICTORY_HAPTICS_GAIN_DB").ok())
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|db| db.is_finite())
        .unwrap_or(DEFAULT_GAIN_DB);
    10f32.powf(db / 20.0)
}

unsafe fn pad_haptics_group(base: usize) -> Option<usize> {
    // SAFETY: globals of the mapped title image.
    unsafe {
        let manager = std::ptr::read_volatile((base + MANAGER) as *const usize);
        if manager == 0 {
            return None;
        }
        let id = std::ptr::read_volatile((base + PAD_HAPTICS_ID) as *const u16);
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32);
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        (id != 0xffff && u32::from(id) < count && groups != 0)
            .then(|| groups + usize::from(id) * GROUP_SIZE)
    }
}

unsafe extern "system" fn output_step(group: usize, a2: usize, a3: usize, a4: usize) -> usize {
    let base = IMAGE.load(Ordering::Relaxed);
    // SAFETY: called on the title's mixer thread with a valid group pointer.
    unsafe {
        if pad_haptics_group(base) == Some(group) {
            let channels = std::ptr::read_volatile((group + GROUP_CHANNELS) as *const u32) as usize;
            if channels > 0 {
                let buffers = (group + GROUP_BUFFERS) as *const *const f32;
                let left = *buffers;
                let right = if channels >= 2 { *buffers.add(1) } else { left };
                if !left.is_null() && !right.is_null() {
                    if LOG.load(Ordering::Relaxed) && !DESCRIBED.swap(true, Ordering::Relaxed) {
                        tracing::info!(group = format_args!("{group:#x}"), channels, "haptics: capturing PadHaptics submix");
                    }
                    let left = std::slice::from_raw_parts(left, FRAME);
                    let right = std::slice::from_raw_parts(right, FRAME);
                    if let Ok(mut guard) = RING_STATE.try_lock()
                        && let Some(ring) = guard.as_mut()
                    {
                        ring.push(left, right);
                    }
                }
            }
        }
        let original = TRAMPOLINE.load(Ordering::Relaxed);
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize, usize, usize) -> usize>(
            original,
        )(group, a2, a3, a4)
    }
}

/// Builds the 17-byte `jmp qword ptr [rip + 0]` absolute indirect jump patch
/// plus 3 trailing NOPs that replaces [`OUTPUT_PROLOGUE`].
fn build_jump_patch(dest: u64) -> [u8; 17] {
    let mut patch = [0x90u8; 17];
    // FF 25 00 00 00 00 = jmp qword ptr [rip + 0]
    patch[0..6].copy_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    patch[6..14].copy_from_slice(&dest.to_le_bytes());
    patch
}

/// Hooks `PadHaptics` mixer output and starts the DualSense USB WASAPI haptics thread.
///
/// # Safety
/// The title image of `size` bytes at `base` stays mapped and has not started running yet.
pub unsafe fn install(hash_known: bool, base: usize, size: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FlushInstructionCache, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlAddFunctionTable, RtlDeleteFunctionTable,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
        VirtualAlloc, VirtualFree, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if !hash_known || !sony_pad::enabled() {
        return;
    }
    LOG.store(
        std::env::var_os("LARP_HAPTICS_LOG")
            .or_else(|| std::env::var_os("VICTORY_HAPTICS_LOG"))
            .is_some_and(|v| v == "1"),
        Ordering::Relaxed,
    );
    if OUTPUT_STEP + OUTPUT_PROLOGUE.len() > size {
        return;
    }
    let at = base + OUTPUT_STEP;
    // SAFETY: inside mapped image (checked above).
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, OUTPUT_PROLOGUE.len()) };
    if found != OUTPUT_PROLOGUE {
        tracing::debug!("haptics: mixer prologue mismatch; skipping");
        return;
    }

    // SAFETY: fresh page for trampoline + unwind table.
    let page = unsafe { VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) }.cast::<u8>();
    if page.is_null() {
        return;
    }

    // SAFETY: writing into our freshly allocated 4 KiB page.
    unsafe {
        std::ptr::copy_nonoverlapping(OUTPUT_PROLOGUE.as_ptr(), page, 17);
        // mov rax, imm64; jmp rax
        *page.add(17) = 0x48;
        *page.add(18) = 0xB8;
        let back = (at + 17) as u64;
        std::ptr::copy_nonoverlapping(back.to_le_bytes().as_ptr(), page.add(19), 8);
        *page.add(27) = 0xFF;
        *page.add(28) = 0xE0;

        std::ptr::copy_nonoverlapping(OUTPUT_UNWIND.as_ptr(), page.add(48), OUTPUT_UNWIND.len());
        let rf = IMAGE_RUNTIME_FUNCTION_ENTRY {
            BeginAddress: 0,
            EndAddress: 29,
            Anonymous: windows_sys::Win32::System::Diagnostics::Debug::IMAGE_RUNTIME_FUNCTION_ENTRY_0 {
                UnwindInfoAddress: 48,
            },
        };
        let rf_ptr = page.add(64).cast::<IMAGE_RUNTIME_FUNCTION_ENTRY>();
        rf_ptr.write(rf);
        if !RtlAddFunctionTable(rf_ptr, 1, page as u64) {
            VirtualFree(page.cast(), 0, MEM_RELEASE);
            return;
        }
        let mut old = 0;
        if VirtualProtect(page.cast(), 0x1000, PAGE_EXECUTE_READ, &mut old) == 0 {
            RtlDeleteFunctionTable(rf_ptr);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
            return;
        }
        FlushInstructionCache(GetCurrentProcess(), page.cast(), 29);

        *RING_STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ring::new(RING));
        let gain = gain_from_env();
        GAIN.store(gain.to_bits(), Ordering::Relaxed);
        TRAMPOLINE.store(page as usize, Ordering::Relaxed);
        IMAGE.store(base, Ordering::Relaxed);

        let dest = (output_step as unsafe extern "system" fn(usize, usize, usize, usize) -> usize as usize) as u64;
        let patch = build_jump_patch(dest);

        if VirtualProtect(at as *const _, patch.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            RtlDeleteFunctionTable(rf_ptr);
            VirtualFree(page.cast(), 0, MEM_RELEASE);
            return;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, patch.len());

        if let Err(e) = std::thread::Builder::new()
            .name("sony-pad: haptics".into())
            .spawn(player::run)
        {
            tracing::warn!(error = %e, "haptics: player thread did not start");
            return;
        }
        tracing::info!(
            gain_db = format_args!("{:.1}", 20.0 * gain.log10()),
            "haptics: hooked PadHaptics mixer for DualSense 4-ch USB audio actuators"
        );
    }
}

mod player {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient,
        IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::GUID;

    use super::{BACKLOG, GAIN, PadKind, RATE, RING_STATE, sony_pad};

    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    const BUFFER_HNS: i64 = 400_000;
    const TARGET_FRAMES: u32 = RATE / 1000 * 25;
    const FLOAT_TAG: u16 = 3;
    const EXTENSIBLE_TAG: u16 = 0xfffe;
    const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    pub fn run() {
        // SAFETY: COM initialization for this thread.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            tracing::warn!(error = %e, "haptics: CoInitializeEx failed");
            return;
        }
        let mut announced = false;
        while !sony_pad::is_stopping() {
            if sony_pad::active_kind() == Some(PadKind::DualShock4) {
                clear_ring();
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
            // SAFETY: COM calls on this initialized thread.
            match unsafe { find() } {
                Ok(Some((device, name))) => {
                    announced = false;
                    // SAFETY: valid device from `find`.
                    let _ = unsafe { play(&device, &name) };
                }
                Ok(None) if !announced => {
                    tracing::debug!("haptics: no 4-ch DualSense USB audio endpoint found yet; retrying");
                    announced = true;
                }
                _ => {}
            }
            clear_ring();
            std::thread::sleep(Duration::from_secs(3));
        }
    }

    fn clear_ring() {
        if let Some(ring) = RING_STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            ring.clear();
        }
    }

    fn is_dualsense(name: &str) -> bool {
        name.contains("DualSense") || name.contains("Wireless Controller")
    }

    unsafe fn find() -> windows::core::Result<Option<(IMMDevice, String)>> {
        // SAFETY: COM enumeration and property queries.
        unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            for i in 0..list.GetCount()? {
                let device = list.Item(i)?;
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else { continue };
                let Ok(mut value) = store.GetValue(&FRIENDLY_NAME) else { continue };
                let inner = &value.Anonymous.Anonymous;
                let name = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                    inner.Anonymous.pwszVal.to_string().unwrap_or_default()
                } else {
                    String::new()
                };
                let _ = PropVariantClear(&mut value);
                if !is_dualsense(&name) {
                    continue;
                }
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let format = client.GetMixFormat()?;
                let channels = (*format).nChannels;
                CoTaskMemFree(Some(format.cast()));
                if channels == 4 {
                    return Ok(Some((device, name)));
                }
            }
            Ok(None)
        }
    }

    unsafe fn play(device: &IMMDevice, name: &str) -> windows::core::Result<()> {
        // SAFETY: WASAPI shared-mode render loop.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            let f = *format;
            let float = f.wFormatTag == FLOAT_TAG
                || (f.wFormatTag == EXTENSIBLE_TAG && f.cbSize >= 22 && {
                    let sub = (format as *const u8).add(24).cast::<GUID>().read_unaligned();
                    sub == FLOAT_SUBTYPE
                });
            let channels = usize::from(f.nChannels);
            let rate = f.nSamplesPerSec;
            let bits = f.wBitsPerSample;
            let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, format, None);
            CoTaskMemFree(Some(format.cast()));
            init?;
            if channels < 4 || !((float && bits == 32) || (!float && bits == 16)) {
                static LOGGED_FMT: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGGED_FMT.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        name,
                        channels,
                        rate,
                        bits,
                        float,
                        "haptics: unsupported DualSense endpoint mix format; skipping audio haptics"
                    );
                }
                return Ok(());
            }
            if rate != RATE {
                tracing::warn!(rate, "haptics: DualSense endpoint rate is not 48 kHz");
            }
            let buf_frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            sony_pad::set_haptics_active(true);
            tracing::info!(name, channels, rate, bits, float, "haptics: playing 4-ch USB actuator audio");

            let target = TARGET_FRAMES.min(buf_frames);
            let mut tmp = vec![[0.0f32; 2]; buf_frames as usize];

            while !sony_pad::is_stopping() && sony_pad::active_kind() != Some(PadKind::DualShock4) {
                std::thread::sleep(Duration::from_millis(3));
                let Ok(pad) = client.GetCurrentPadding() else { break };
                if pad >= target {
                    continue;
                }
                let want = (target - pad) as usize;
                let got = {
                    let mut guard = RING_STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ring) = guard.as_mut() {
                        ring.trim(BACKLOG);
                        ring.pop_into(&mut tmp[..want])
                    } else {
                        0
                    }
                };
                if got == 0 {
                    continue;
                }
                let Ok(dst) = render.GetBuffer(got as u32) else { break };
                let gain = f32::from_bits(GAIN.load(Ordering::Relaxed));
                if float {
                    let out = std::slice::from_raw_parts_mut(dst.cast::<f32>(), got * channels);
                    out.fill(0.0);
                    for (frame, o) in tmp[..got].iter().zip(out.chunks_exact_mut(channels)) {
                        o[2] = (frame[0] * gain).clamp(-1.0, 1.0);
                        o[3] = (frame[1] * gain).clamp(-1.0, 1.0);
                    }
                } else {
                    let out = std::slice::from_raw_parts_mut(dst.cast::<i16>(), got * channels);
                    out.fill(0);
                    for (frame, o) in tmp[..got].iter().zip(out.chunks_exact_mut(channels)) {
                        o[2] = ((frame[0] * gain).clamp(-1.0, 1.0) * 32767.0) as i16;
                        o[3] = ((frame[1] * gain).clamp(-1.0, 1.0) * 32767.0) as i16;
                    }
                }
                if render.ReleaseBuffer(got as u32, 0).is_err() {
                    break;
                }
            }

            sony_pad::set_haptics_active(false);
            let _ = client.Stop();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions, Mnemonic};

    #[test]
    fn jump_patch_decodes_to_indirect_rip_zero() {
        let base_rip: u64 = 0x14000_0000 + OUTPUT_STEP as u64;
        let dest: u64 = 0x7FF7_DEAD_BEEF_1234;
        let patch = build_jump_patch(dest);
        let mut decoder = Decoder::with_ip(64, &patch, base_rip, DecoderOptions::NONE);
        let insn = decoder.decode();
        assert_eq!(insn.mnemonic(), Mnemonic::Jmp);
        assert_eq!(insn.len(), 6);
        assert!(insn.is_ip_rel_memory_operand());
        assert_eq!(insn.ip_rel_memory_address(), base_rip + 6);
        assert_eq!(u64::from_le_bytes(patch[6..14].try_into().unwrap()), dest);
        assert_eq!(&patch[14..17], &[0x90, 0x90, 0x90]);
    }
}
