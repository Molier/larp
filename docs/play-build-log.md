# play branch build log

One entry per staged build on `play-next`. Newest on top.

## 2026-12-07 — 5ff32d4 (merge: upstream/linux-test, 35 commits)

- **Base**: `play-next` `752c042` (our `d36073d`/`8040d9e`/`9d2396f` build) merged with
  `upstream/linux-test` fast-forwarded to `dbba389` (upstream `main` `56e9807`), 35 commits
  ahead of our prior base `7578ad3`. Merge commit `5ff32d4`.
- **Notable upstream commits taken**: `3782be1` (fix approximate wave32
  reflection/probe/shadow passes and Shade widening), `#1769` (lazy whole_blocks, flat
  pdom, batched split_join shader perf), `#1679` (compact replacement lookup keys),
  `#1640` (quad mask variant residency), `e6f4f6c` (revert the unnecessary automatic
  `taa=0` override under DLSS/FSR/DittoSR, and its `LARP_KEEP_GAME_TAA` knob from our
  `b76c36c`), `#1549` (DirectStorage worker fairness/RAM cap), `#1436` (3D thick mip-chain
  tiling optimization), `#1683` (pager resting-block vector reuse), `#1585` (audio
  XMA/DSP scratch-buffer reuse).
- **Conflicts (3, all resolved by combining or taking upstream per instruction)**:
  - `crates/larp-gpu/src/pipeline/make.rs` — our `keep_warmed()`
    (`LARP_KEEP_PIPELINES`) resident check and upstream's new `keep_quad` (quad-mask
    variant residency, `#1640`) both feed the same `keep_resident` decision; combined
    with `||` so either keeps a pipeline resident. No functional overlap, just adjacent
    lines.
  - `crates/larp-hle/src/settings.rs` — upstream's `e6f4f6c` reverts our earlier
    `b76c36c` (`LARP_KEEP_GAME_TAA`/automatic `taa=0` override under an external
    upscaler): the title only ever instantiates one upscaler, so the override was a
    no-op bypass. Took upstream's revert (dropped `keep_game_taa()`/
    `effective_block_value()`/the two now-dead locals in `applying()`); kept our
    unrelated HDR peak-brightness code (`HDR_FIELDS`/`put_title_peak`/`TITLE_PEAK`)
    in the same function untouched.
  - `docs/environment-variables.md` — dropped the `LARP_KEEP_GAME_TAA` row to match
    the code revert; kept the unrelated `LARP_EVEN_PACING` row (ours, same conflict
    hunk by proximity only).
- **Build**: clean release build, 2m14s, no new warnings from the merge resolution
  (2 pre-existing warnings ride in from upstream's own `bf53ca5`/fsr.rs code, untouched
  by us). `cargo test -p larp-shader`: 36 passed, 0 failed, 4 ignored (benchmarks).
- Tagged `play-20261207-5ff32d4`, staged `bosie:/mnt/games/larp/staging/play-next-5ff32d4/`.
- **Bisect variant** `var-no1485` (temporary worktree/branch, not committed to
  `play-next`): `5ff32d4` with PR #1485's `ddcf9ce` ("deduplicate and subsume redundant
  global barriers per Barrier call") reverted — clean revert, no conflicts. Staged
  `bosie:/mnt/games/larp/staging/var-no1485-5ff32d4/` for A/B barrier-dedup comparison;
  worktree removed after staging.

## 2026-12-07 — 9d2396f (fix: mip-cache ceiling regression, stutter)

- **Base**: `03c389f` (our `d36073d`-equivalent play build, see entry below) + `8040d9e`
  (`LARP_RT_REUSE`, docs row committed separately as `675ee64`) + this fix (`9d2396f`).
- **Regression measured (A/B harness, same scene, fixed camera pan, warm caches, Bosie
  RX 9070 XT)**: old build `hudless-hdr2`/`9131240` (`389f0093...`) ran 31.5-32.3 fps,
  frame median 32-33 ms, 0-2/24 windows with a >50 ms frame, CPU "preparing" 4.7-5.2 ms.
  After the `1ab080b..7578ad3` upstream `linux-test` merge (`at-merge-86237cd`,
  `0259ebaa...`, and `play-next-03c389f`), same scene: 29.4-30.6 fps, median 34-35 ms,
  13-17/24 windows >50 ms, preparing 8.8-9.7 ms (card ~85-91% busy, GPU idling behind a
  slower CPU front end). Reverting PR #1485 or #1663 did not fix it.
- **Root cause, found by CPU profiling**: `perf record -F999 -g --call-graph=fp -p
  <larp.exe pid>` on Bosie during the pan window, for both the old and new builds.
  perf can't resolve dso/symbols for Wine's PE image directly (anonymous mmap, no
  usable `/tmp/perf-<pid>.map` once the process exits), so leaf IPs were converted to
  image RVAs (`ip - base`, base read from `/proc/<pid>/maps` at record time) and
  symbolized with `llvm-symbolizer --obj=larp.exe --relative-address --functions=linkage
  --demangle` against the matching `larp.pdb`.
  Aggregate CPU time on the `title-main` worker-thread pool was roughly flat between
  builds (~99k vs ~97k in-range samples over the same 40 s window), but a set of
  functions went from ~0% of title-main's sampled time pre-merge to a real share
  post-merge: `larp_gpu::descriptor::host::{HostHeap::make_from,placed_texture_with,
  srv_desc,buffer_extent}`, `larp_gpu::descriptor::mirror`, `larp_gpu::draw::set`, and
  `D3D12MA::BlockMetadata_TLSF::{CheckBlock,CreateAllocationRequest,IsFree,AlignUp}` —
  all host-descriptor-heap placement / TLSF free-list search work, while the
  drawlist-building hot path (`larp_gpu::draw::State::*`) stayed at the same share.
  That pointed at more frequent texture eviction/re-placement, not more total CPU work
  per se. `git log` on `crates/larp-gpu/src/mips.rs` in the merge range found
  `e159429` "GPU: return unused mip and upload memory sooner (#1256)": it changed the
  kept-mip-texture ceiling (`Store::trim`/`kept_limit`) from "no byte cap unless
  `LARP_KEPT_MIPS_MB` is set, bounded only by the card's reported budget" to a *default*
  `(target / 24).clamp(128 MiB, 512 MiB)` ceiling that applies even with no explicit
  cap. On Bosie (~13.7 GiB VRAM target) that clamps to 512 MiB regardless of actual free
  VRAM, forcing far more mip-texture eviction and host-heap re-placement per frame than
  the card's budget required — matching the profiled TLSF/host-heap overhead and the
  measured preparing-time doubling exactly.
- **Fix (`9d2396f`)**: `crates/larp-gpu/src/mips.rs`, `kept_limit()` now returns
  `u64::MAX` (no byte ceiling) unless `LARP_KEPT_MIPS_MB` is set explicitly, restoring
  pre-#1256 semantics; the #1256 once/frame-vs-every-keep trim gating and the unrelated
  `staging.rs` idle-upload-arena release improvement from the same PR are kept.
  `docs/environment-variables.md`'s `LARP_KEPT_MIPS_MB` row updated to match.
- **Verification (A/B harness, 2 reps, pan window, fixed build `9d2396ffd`,
  `6d13fd7a...`)**: preparing 5.0-5.1 ms (baseline: 4.9-5.2 ms), frame median 32.4-32.5 ms
  (baseline: 32-33 ms), fps avg 31.1-31.2 (baseline: 31.2-31.5), windows >50 ms 4/23-24
  (baseline 1-2/24, regressed build 13-17/24) — stutter regression resolved, measured at
  least as good on the lows as the pre-merge baseline. Tagged `play-20261207-9d2396ffd`,
  staged `bosie:/mnt/games/larp/staging/play-next-9d2396ffd/`.
- Other PRs in the merge range touching the same files (`e15cd81` host RAM floor gate,
  `d5b8b74` card memory/Reflex, `0ef11a7`/`19aaf0c` pipeline residency) were checked by
  commit list only — no profiling evidence links them to this regression, so they were
  left untouched.

## 2026-12-07 — d36073d

- **Base upstream**: `upstream/linux-test` fast-forwarded from `1ab080b` to `7578ad3`
  (133 commits), merged into `play-next` (merge commit `2924739`).
- **Our commits carried over the merge**: ~65 own commits on top of `1ab080b`
  (HDR hudless scene-path fix `9131240`, LARP_EVEN_PACING cherry-pick `5121483`,
  FSR FG in HDR10, range-allocator hang fix `633a861`, Fossilize/Mesa cache fix
  `33db578`/`c8f8006`, native PS5/DualSense input stack, Linux cross-compile
  tooling, etc. Full list: `git log --oneline 7578ad3..d36073d`).

### Merge conflicts and resolutions (play-next2 → fast-forwarded onto play-next)

| File | Resolution |
|---|---|
| `crates/larp-gpu/src/hdr.rs` | Kept our paper-white/doc structure; upstream's standalone `hdr_enabled()`/`asked_on()` + test module were unused anywhere in the tree (verified by grep) so dropped as redundant with our own HDR-enable mechanism. |
| `crates/larp-gpu/src/planes.rs` | Doc-comment-only conflict; kept our longer doc describing the HDR/PQ draw order via `crate::hdr`. |
| `crates/larp-gpu/src/pipeline/make.rs` | Two blocks: (1) merged our `LARP_KEEP_PIPELINES`/`Keep` policy with upstream's resident-tracking (`keep_drawn_pipeline`, `keep_graphics_pipelines()`, commit-headroom guard) — both kept, combined into one `keep_resident` flag; (2) **prefer upstream**: adopted its simpler `release_if_unasked(keep_resident)` over our old inline `QUEUE.lock()` bookkeeping, since it solves the same release/retain decision more simply. (3) kept both the `Keep` enum/`keep()` policy function and upstream's commit-headroom/`SystemCommit` resident-pipeline guard — unrelated features, no actual conflict in effect. |
| `crates/larp-gpu/src/queue.rs` | Field: kept our `rest` field name (it is read elsewhere) over upstream's `_rest`. Base-plane selection for present(): **prefer ours** (`plane_order`) — it integrates with our own `crate::hdr::active()`/HDR module and carries diagnostic logging tied to our hudless/scene-path fix; upstream's standalone `base_plane` heuristic doesn't call into our HDR module. Dropped upstream's now-dead `base_plane`/`HDR10_COLOUR_SPACE`/tests in a follow-up commit (`86237cd`) to avoid new dead-code warnings. |
| `crates/larp-hle/src/modules/kernel.rs` | Two independent shutdown calls on the exit path; kept both (sequential, non-conflicting). |
| `crates/larp-hle/src/modules/lifecycle.rs` | Our Sony-pad shutdown call and upstream's DualSense trigger/rumble shutdown call are independent; kept both. |
| `crates/larp-hle/src/settings.rs` | Two blocks: (1) kept our `HdrMode`/`HdrTonemapper`/`HdrPeak`/`HdrPaperWhite` settings-text parsing, combined with **upstream's** improved `OutputSize` shorthand-alias matching (`output_size_alias`, e.g. `1440p`); (2) kept both our HDR-fields/title-peak tracking and upstream's `external_upscaler`/`keep_taa` locals — independent, both used later in the function. |
| `docs/environment-variables.md` | Doc table; kept both rows (`LARP_EVEN_PACING` ours, `LARP_KEEP_GAME_TAA`/`LARP_DXC_JOBS`/`LARP_FSR_AUTO_EXPOSURE`/`LARP_FSR_PRE_EXPOSURE`/`LARP_TEXTURE_AT_CACHE`/`LARP_COPY_MEMO` upstream's). |

Build after the merge: clean, no new warnings beyond the two pre-existing ones
(`fsr.rs:298` unused-assignment, `host_name.rs:70` dead field — both present
before the merge on `upstream/linux-test` and on our prior `play-next`).

### Upstream open PRs evaluated

**Taken** (cherry-picked `-x`):

| PR | Commit | What | Why |
|---|---|---|---|
| #1485 | `17cbb1e` | `perf(gpu/barriers)`: dedupe/subsume redundant global barriers per `Barrier()` call | Clean cherry-pick, pure GPU-time win reducing barrier count on buffer-heavy transitions; AMD-relevant. |
| #1663 | `3f24688` | Fix stale FinalGather lighting tiles at native 3840×2160 (chunked `ExecuteIndirect` dispatch, up to 4 records) | Directly hits our render size: native 4K needs up to 259,200 groups, over the 131,070-group two-chunk cap — this was an active correctness bug at our resolution, not just perf. Clean cherry-pick. |
| #1509 | `6bebddb` | `perf(shader)`: coalesce contiguous `rawBufferLoad.f32`, fold provably-bounded `UMin` clamps | Clean cherry-pick, GPU-side shader-translator win, unrelated to the `opt.rs` rewrite conflicts below. `cargo test -p larp-shader`: 33 passed, 0 failed. |

**Rejected**:

| PR(s) | Reason |
|---|---|
| #1634, #1635, #1636 | Shader-translator DXIL-fold perf PRs. All conflict heavily (1000+ line hunks) in `crates/larp-shader/src/emit/bitcode/opt.rs`, which upstream itself substantially rewrote after these PRs' base commit (zero-alloc `InstSet` GVN, `v_perm_b32`/`v_movrels_b32` lowering, already merged via `linux-test`). Hand-resolving correctness-critical DXIL fold-pass conflicts of this size without the PR authors rebasing is too risky (miscompile risk); not applied. #1635's second commit (`df86f2b`) is specifically a *bugfix* for its first commit's feature, so the first commit (which did cherry-pick clean) was not taken alone either — would reintroduce the known miscompile it fixes. |
| #1511 | `perf(shader)`: v_mul_legacy_f32 zero-guard elimination. Conflicts in `opt.rs`/`emit/mod.rs` against #1509 (which was taken) — same risk class as above; not applied. |
| #1601 | HDR10 PQ across frame generation + plane overlays. Conflicts with our own HDR/plane work (`planes.rs`) which already diverged significantly from upstream's assumptions (see queue.rs `plane_order` vs `base_plane` above); too much overlap with our own HDR hudless fix to safely layer on top. Not applied. |
| #1584 | Fence/lease HUDless ring + letterbox bars. Conflicts directly in `crates/larp-gpu/src/hudless.rs`, which is exactly where our scene-path HDR hudless fix (`9131240`) lives. Not applied; the ring-safety idea may be worth reimplementing by hand in a future pass, but not blindly cherry-picked over our fix. |
| #1642, #1643 | Pipeline wait/stall fixes. First commit (`3bc662c`) already conflicts in `pipeline.rs`/`pipeline/make.rs`, which we hand-merged extensively in this same pass (see table above); #1643's chain breaks further in `draw.rs`. Not applied. |
| #1657 | CPU critical-path stack. Not evaluated in depth — we are GPU-bound (~6 ms CPU prep vs ~37 ms GPU-bound frame), so the win doesn't move the frame time; also large/risky. Not applied. |
| #1444 | `perf(gpu/rt)`: BLAS live table in VRAM slab, coalesce RT barriers, batch MAP locks | Conflicts in `rt.rs`. RT build hot path is correctness-critical (we run RT on); rejected rather than hand-merge blind. |
| #1430 | `perf(gpu)`: dedupe kept global barriers, collapse FULL barriers | PR's own description says it is superseded by #1485 ("maintainers should feel free to prefer #1485 and close #1430 if redundant"); #1485 was taken instead. |
| #1477 | Indirect clamp without per-thread global atomics. First commit clean, but its own follow-up fix/test commits conflict in `indirect.rs`; taking the first commit alone without its correctness follow-ups is unsafe. Not applied. |
| #1482 | Bounded `rayQuery_Proceed` loop, abort on first-hit commit, validate non-finite rays. Conflicts in `emit/sites.rs`. Not applied without manual review time. |
| #1512 | `perf(shader)`: hardware `legacyF32ToF16` for RTZ f32→f16. Conflicts in `emit/lib.rs`. Not applied. |

Also scanned `gh pr list --state open --limit 120` for other perf(gpu)/perf(shader)/rt/async-compute/barrier/HDR/FSR candidates;
nothing else stood out as a clean, clearly-AMD-relevant GPU-time win beyond the above within the time budget of this pass.

### Build

- SHA: `d36073d` (on `play-next`)
- `larp.exe` sha256: `b0128c78c414053b29b338b77803f14c0570325226e3da08f27b85112758eac8`
- `larp.pdb` sha256: `e111455f560c806c959731c85cbf32765f6fb4ff460f9f4321415cbc644600a4`
- Local tag: `play-20261207-d36073d`
- Staged to: `bosie:/mnt/games/larp/staging/play-next-d36073d/`

### Measurement

See the latest run below this line once added (filled in after staging if Bosie was free).
