//! Title pad effects hook: captures RGB light bar colors (DualSense & DualShock 4)
//! and L2/R2 adaptive trigger effects (DualSense) from the title's effect list
//! handler (slot 7 of the pad class vtable, `base + 0x65f1cf0 -> base + 0xc16250`).
//!
//! Enabled automatically alongside `sony_pad` (set `LARP_SONY_PAD=0` to disable,
//! `LARP_PAD_EFFECTS_LOG=1` to log observed effect kinds).

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::sony_pad::{self, LIGHT_BAR_DEFAULT, Output, Trigger};

const SLOT: usize = 0x65f_1cf0;
const HANDLER: usize = 0xc1_6250;

#[repr(C)]
struct EffectList {
    items: *const *const u8,
    count: u32,
}

type Handler = extern "system" fn(usize, *const EffectList);
type EffectKind = extern "system" fn(*const u8) -> i32;

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static SEEN: Mutex<Option<HashSet<(i32, [u8; 24])>>> = Mutex::new(None);
static LOG: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Output> = Mutex::new(Output {
    triggers: [None, None],
    light_bar: None,
});

fn apply(state: &mut Output, kind: i32, fields: &[u8; 24]) {
    let target = u32::from_le_bytes(fields[..4].try_into().unwrap());
    let v = &fields[8..];
    let trigger = match target {
        2 => Some(0),
        3 => Some(1),
        _ => None,
    };
    let effect = match kind {
        1 if target == 4 => {
            state.light_bar = Some([v[0], v[1], v[2]]);
            return;
        }
        2 if target == 4 => {
            state.light_bar = Some(LIGHT_BAR_DEFAULT);
            return;
        }
        2 => Trigger::Off,
        3 => Trigger::Feedback { position: v[0], strength: v[1] },
        4 => Trigger::Weapon { start: v[0], end: v[1], strength: v[2] },
        5 => Trigger::Vibration { position: v[0], amplitude: v[1], frequency: v[2] },
        7 => Trigger::MultiFeedback(v[..10].try_into().unwrap()),
        8 => Trigger::Slope {
            start: v[0],
            end: v[1],
            start_strength: v[2],
            end_strength: v[3],
        },
        9 => Trigger::MultiVibration {
            frequency: v[0],
            amplitudes: v[1..11].try_into().unwrap(),
        },
        _ => return,
    };
    if let Some(i) = trigger {
        state.triggers[i] = Some(effect);
    }
}

extern "system" fn hook(pad: usize, list: *const EffectList) {
    // SAFETY: the title passes its effect list; each item is an object whose
    // vtable[1] returns its kind, followed by at least 24 bytes of fields.
    unsafe {
        if !list.is_null() {
            let list = &*list;
            if !list.items.is_null() && list.count > 0 && list.count < 256 {
                let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
                for i in 0..list.count as usize {
                    let effect = *list.items.add(i);
                    if effect.is_null() {
                        continue;
                    }
                    let table = *(effect as *const *const usize);
                    if table.is_null() {
                        continue;
                    }
                    let get_kind: EffectKind = std::mem::transmute(*table.add(1));
                    let kind = get_kind(effect);
                    let mut fields = [0u8; 24];
                    std::ptr::copy_nonoverlapping(effect.add(8), fields.as_mut_ptr(), 24);
                    apply(&mut state, kind, &fields);
                    if LOG.load(Ordering::Relaxed) {
                        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                        if seen.get_or_insert_with(HashSet::new).insert((kind, fields)) {
                            tracing::info!(
                                kind,
                                table = format_args!("{:#x}", table as usize),
                                fields = format_args!("{fields:02x?}"),
                                "pad effect"
                            );
                        }
                    }
                }
                let snap = *state;
                drop(state);
                sony_pad::show(snap);
            }
        }
        let orig = ORIGINAL.load(Ordering::Acquire);
        if orig != 0 {
            let original: Handler = std::mem::transmute(orig);
            original(pad, list);
        }
    }
}

/// Hooks the title's pad effect handler if the image matches the expected slot/handler.
///
/// # Safety
/// The title image of `size` bytes at `base` stays mapped and has not started running yet.
pub unsafe fn install(hash_known: bool, base: usize, size: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    if !hash_known || !sony_pad::enabled() {
        return;
    }
    let log = std::env::var_os("LARP_PAD_EFFECTS_LOG")
        .or_else(|| std::env::var_os("VICTORY_PAD_EFFECTS_LOG"))
        .is_some_and(|v| v == "1");
    LOG.store(log, Ordering::Relaxed);
    if SLOT + 8 > size {
        return;
    }
    let at = (base + SLOT) as *mut usize;
    // SAFETY: inside mapped image (checked above); title has not started yet.
    unsafe {
        if *at != base + HANDLER {
            tracing::debug!("pad effects: vtable slot did not match expected handler; skipping");
            return;
        }
        ORIGINAL.store(*at, Ordering::Release);
        let mut old = 0;
        if VirtualProtect(at.cast(), 8, PAGE_READWRITE, &mut old) == 0 {
            tracing::warn!("pad effects: VirtualProtect failed; skipping");
            return;
        }
        *at = hook as *const () as usize;
        VirtualProtect(at.cast(), 8, old, &mut old);
    }
    sony_pad::start();
    tracing::info!(log, "pad effects: hooked title pad_effects vtable for Sony light bar & triggers");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(bytes: &[u8]) -> [u8; 24] {
        let mut f = [0u8; 24];
        f[..bytes.len()].copy_from_slice(bytes);
        f
    }

    #[test]
    fn decodes_lightbar_and_triggers() {
        let mut s = Output::default();
        apply(&mut s, 1, &fields(&[4, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0x10, 0x20]));
        assert_eq!(s.light_bar, Some([0xFF, 0x10, 0x20]));
        apply(&mut s, 4, &fields(&[3, 0, 0, 0, 0, 0, 0, 0, 2, 6, 3]));
        assert_eq!(s.triggers[1], Some(Trigger::Weapon { start: 2, end: 6, strength: 3 }));
        apply(&mut s, 2, &fields(&[4]));
        assert_eq!(s.light_bar, Some(LIGHT_BAR_DEFAULT));
    }
}
