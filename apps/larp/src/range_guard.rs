//! A guard on one of the title's range allocators (`larp_game::hooks`
//! `RangeAllocator` has its layout): its free walks the list of ranges back
//! to the previous free one with no other end, so a list that turns in a
//! circle among held ranges keeps the freeing thread, the allocator's lock
//! and with them the frame turning until the title's watchdog ends the
//! process (`stall: no frame begun`, then a write to 0 at +0x2215c35).
//!
//! The allocate functions assume the handle holds no range; the one caller
//! frees and allocates under two takings of the lock after reading the size
//! without it, so two threads resizing one entry give its handle a second
//! place in the list. Here a handle that still holds a range is freed
//! before it is given another (the entry's record already says it holds
//! none: the caller cleared it under the lock), and a free whose walk would
//! not end is not done (the range stays held; the handle is refused its next
//! range rather than placed twice). Each case is logged. All three hooks
//! run under the title's lock, the one every reader and writer of the nodes
//! takes.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use larp_game::hooks::RangeAllocator;

/// The build's table and the image's base, set before the detours.
static TABLE: OnceLock<(RangeAllocator, usize)> = OnceLock::new();

/// The functions as they were.
static FREE: AtomicUsize = AtomicUsize::new(0);
static ALLOC_FRONT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BACK: AtomicUsize = AtomicUsize::new(0);

/// Handles given a range while they held one (freed first).
static SECOND_PLACES: AtomicU64 = AtomicU64::new(0);
/// Frees not done: their walk would not have ended.
static CIRCLES: AtomicU64 = AtomicU64::new(0);
/// Allocations refused: the handle still held a range it could not free.
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// Whether the `n`th case of a kind is logged: the first 20, then every
/// 1000th.
fn told(n: u64) -> bool {
    n <= 20 || n.is_multiple_of(1000)
}

/// The allocator's nodes as its globals say now.
struct Nodes {
    t: RangeAllocator,
    at: usize,
    count: u32,
    first_free: u16,
    head: u16,
    tail: u16,
}

impl Nodes {
    /// # Safety
    /// The title's image at `image`, the table for it; under the title's
    /// lock of the allocator.
    unsafe fn now(t: &RangeAllocator, image: usize) -> Option<Self> {
        // SAFETY: the image's globals, by the contract.
        unsafe {
            let at = ((image + t.nodes) as *const usize).read_volatile();
            let count = ((image + t.node_count) as *const u32).read_volatile();
            let first_free = ((image + t.first_free) as *const u16).read_volatile();
            if at == 0 || count == 0 || u32::from(first_free) >= count {
                return None;
            }
            Some(Self {
                t: *t,
                at,
                count,
                first_free,
                head: ((image + t.head) as *const u16).read_volatile(),
                tail: ((image + t.tail) as *const u16).read_volatile(),
            })
        }
    }

    /// # Safety
    /// `i` below `count`.
    unsafe fn u16_at(&self, i: u16, field: usize) -> u16 {
        // SAFETY: a node of the array, by the contract.
        unsafe { ((self.at + self.t.node * usize::from(i) + field) as *const u16).read_volatile() }
    }

    /// # Safety
    /// `i` below `count`.
    unsafe fn u32_at(&self, i: u16, field: usize) -> u32 {
        // SAFETY: as above.
        unsafe { ((self.at + self.t.node * usize::from(i) + field) as *const u32).read_volatile() }
    }

    fn handle(&self, h: u16) -> bool {
        h < self.first_free
    }

    /// Whether handle `h` holds a range (the free function's own test of a
    /// node that holds none, inverted).
    unsafe fn held(&self, h: u16) -> bool {
        // SAFETY: a handle is below `first_free`, below `count`.
        unsafe {
            self.u32_at(h, self.t.size_at) != 0
                || self.u16_at(h, self.t.next_at) != 0xFFFF
                || self.u16_at(h, self.t.prev_at) != 0xFFFF
        }
    }

    /// Node `x` is a free range (the title's own test).
    fn free(&self, x: u16) -> bool {
        x >= self.first_free && x != self.head && x != self.tail
    }

    /// Whether freeing handle `h` ends: a free neighbour is merged without a
    /// walk; else the walk back along the list from `h`'s previous node
    /// stops at the first node at or above `first_free`. A walk longer than
    /// the nodes there are turns in a circle. Else the nodes it turns
    /// through, the first few.
    unsafe fn free_ends(&self, h: u16) -> Result<(), Vec<u16>> {
        // SAFETY: handles and the nodes they name are below `count` (a
        // node index at or above `first_free` stops the walk before it is
        // read).
        unsafe {
            let (prev, next) = (self.u16_at(h, self.t.prev_at), self.u16_at(h, self.t.next_at));
            if self.free(prev) || self.free(next) {
                return Ok(());
            }
            let mut x = prev;
            let mut path = Vec::new();
            for _ in 0..=self.count {
                if x >= self.first_free {
                    return Ok(());
                }
                if path.len() < 12 {
                    path.push(x);
                }
                x = self.u16_at(x, self.t.prev_at);
            }
            Err(path)
        }
    }
}

/// The free as it was.
fn free_original(handle: u32) {
    let at = FREE.load(Ordering::Acquire);
    // SAFETY: the function as it was, stored by the detour before the hook
    // could be reached.
    let f: extern "system" fn(u32) = unsafe { std::mem::transmute::<usize, extern "system" fn(u32)>(at) };
    f(handle)
}

/// In place of the allocator's `free(handle)`: the free, unless its walk
/// would not end.
extern "system" fn freeing(handle: u32) {
    if let Some((t, image)) = TABLE.get() {
        let h = handle as u16;
        // SAFETY: the image and its table; the title calls the free under
        // its lock of the allocator.
        unsafe {
            if let Some(n) = Nodes::now(t, *image)
                && n.handle(h)
                && n.held(h)
                && let Err(path) = n.free_ends(h)
            {
                let k = CIRCLES.fetch_add(1, Ordering::Relaxed) + 1;
                if told(k) {
                    tracing::error!(
                        "range allocator: the list turns in a circle behind handle {h} (range at {:#x}, {} bytes; nodes \
                         back from it {path:?}); its free is not done so the thread does not turn for ever (case {k}; \
                         {} nodes, free ranges from {})",
                        n.u32_at(h, t.offset_at),
                        n.u32_at(h, t.size_at),
                        n.count,
                        n.first_free,
                    );
                }
                return;
            }
        }
    }
    free_original(handle)
}

/// In place of `alloc_front` or `alloc_back`: a handle that still holds a
/// range is freed first; one that cannot be is refused.
fn allocating(original: &AtomicUsize, end: &str, handle: u32, size: u32) -> u8 {
    // The free is needed to free first: without its detour, no guard.
    if let Some((t, image)) = TABLE.get().filter(|_| FREE.load(Ordering::Acquire) != 0) {
        let h = handle as u16;
        // SAFETY: as in `freeing`: the title allocates under the same lock.
        unsafe {
            if let Some(n) = Nodes::now(t, *image)
                && n.handle(h)
                && n.held(h)
            {
                let k = SECOND_PLACES.fetch_add(1, Ordering::Relaxed) + 1;
                if told(k) {
                    tracing::warn!(
                        "range allocator: handle {h} asked for {size} bytes at the {end} while it holds {} bytes at \
                         {:#x} (two resizes of one entry at once); freed first (case {k})",
                        n.u32_at(h, t.size_at),
                        n.u32_at(h, t.offset_at),
                    );
                }
                freeing(handle);
                if n.held(h) {
                    let r = REFUSED.fetch_add(1, Ordering::Relaxed) + 1;
                    if told(r) {
                        tracing::warn!("range allocator: handle {h} still holds its range; its allocation is refused (case {r})");
                    }
                    return 0;
                }
            }
        }
    }
    let at = original.load(Ordering::Acquire);
    // SAFETY: the function as it was, stored by the detour before the hook
    // could be reached.
    let f: extern "system" fn(u32, u32) -> u8 =
        unsafe { std::mem::transmute::<usize, extern "system" fn(u32, u32) -> u8>(at) };
    f(handle, size)
}

extern "system" fn allocating_front(handle: u32, size: u32) -> u8 {
    allocating(&ALLOC_FRONT, "front", handle, size)
}

extern "system" fn allocating_back(handle: u32, size: u32) -> u8 {
    allocating(&ALLOC_BACK, "back", handle, size)
}

/// Detours the range allocator's free and allocations in the image at
/// `base`, if it is a build we have them for. Call before the title runs.
pub fn install(blake3_hex: &str, base: usize) {
    let Some(t) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.ranges) else {
        tracing::debug!("hook: none for this build (range allocator guard)");
        return;
    };
    let _ = TABLE.set((t, base));
    let placed = [
        ("range_free", &t.free, freeing as *const () as usize, &FREE),
        ("range_alloc_front", &t.alloc_front, allocating_front as *const () as usize, &ALLOC_FRONT),
        ("range_alloc_back", &t.alloc_back, allocating_back as *const () as usize, &ALLOC_BACK),
    ];
    for (name, f, hook, original) in placed {
        // SAFETY: the table is for this exact image (its hash), mapped at
        // `base`; the detour compares the entry; no title code runs yet.
        // Each hook runs the function as it was when its table is not set.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, original) } {
            Ok(()) => tracing::debug!("hook: {name} at title+{:#x} (range allocator guard)", f.rva),
            Err(e) => tracing::warn!("hook: {name} at title+{:#x} not placed: {e} (range allocator guard)", f.rva),
        }
    }
}
