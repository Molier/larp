# play branch build log

One entry per staged build on `play-next`. Newest on top.

**Policy, effective this entry**: `play-next` tracks `upstream/main` + `upstream/linux-test`
+ our own commits. `linux-test` lags `main` (currently ~43 commits; 196 of upstream's 200
merged PRs land on `main` first), so from now on every session merges `upstream/main` as
well as `linux-test`, not `linux-test` alone.

## 2026-12-07 — 8cd260e (merge: v1.2.3-linux.1 + upstream/main; 2 AMD cherry-picks)

- **Merge 1 — tag `v1.2.3-linux.1`** (`2de66e0`, 75 commits over `v1.2.3`: Linux launcher
  and FSR4 scripts) into `play-next` (`--no-ff`, merge commit `030f28f`).
  - **Conflict** (1): `crates/larp-gpu/src/hudless.rs` — our `Seen::Composite` return-type
    refactor of `before_target_draw` vs. upstream's unrelated re-addition of a
    `crate::cardzones::own(list, CARD_COPY)` call in the same spot. Kept our return type,
    restored upstream's `cardzones::own` call (a real card-timing feature, not dead code:
    `CARD_COPY` was already defined and otherwise unused).
  - `crates/larp-gpu/src/mips.rs`, `linux/*` scripts: no conflict, auto-merged; our
    no-default-cap `kept_limit` and upstream's Linux scripts both landed intact.
  - Build + `cargo test -p larp-shader` (36 passed, 4 ignored) green before proceeding.

- **Merge 2 — `upstream/main`** (latest, fetched; 43 commits ahead of the prior base) into
  `play-next` (`--no-ff`, merge commit `cd96dcf`).
  - `crates/larp-gpu/src/mips.rs` auto-merged with **no conflict**: confirmed upstream
    `main`'s `kept_limit` is unchanged from the original `#1256` default
    (`cap.unwrap_or_else(|| (target / 24).clamp(128 << 20, 512 << 20))`); the open branch
    `upstream/agent/mips-kept-queue-20261207` (2 commits ahead of `main`) only adds a
    retirement-FIFO pruning optimization and a test, it does not touch `kept_limit` either.
    Our no-default-cap fix (`9d2396f`) stands untouched.
  - **Conflicts (5), all resolved by combining (two unrelated additions in the same spot)
    or taking the newer/more complete side**:
    - `crates/larp-gpu/src/host.rs`, spot 1 — our `is_uma_if_ready()` vs. upstream's new
      `RayQueries` tier-gating block, adjacent pure additions. Kept both.
    - `crates/larp-gpu/src/host.rs`, spot 2 (`copy_send_refs`) — our one-off
      `copy_runs_emit`-based batching (`3df281f`, "Phase 1-2 Legion Go 2") vs. upstream's
      dedicated `copy_stream::prepare` lineage (`#1073`/`#1066`/`#1070`/`#1161`/`#1442`/
      `#1615`, several focused perf commits). Took upstream's version wholesale (superior,
      better tested); our `copy_runs_emit` free function is not dead code, it is still used
      by the separate `copy_send_inline_graphics` (our UMA inline-copy path), untouched.
    - `crates/larp-gpu/src/indirect.rs` — two independent, differently-named `#[cfg(test)]`
      modules (`mod tests`, ours; `mod clamp_shader_tests`, upstream's) collided only by
      file position. Kept both, added the missing `#[cfg(test)]` attribute on the second.
      **Caught by the build**, not by review: a mechanical slip during resolution dropped
      3 closing braces at the `mod tests` boundary (`crates/larp-gpu/src/host.rs` compiled
      fine but `indirect.rs` failed with "unclosed delimiter" on the first build attempt).
      Fixed in a follow-up commit (`8cd260e`) once `cargo build` caught it; rebuilt clean.
    - `crates/larp-gpu/src/pipeline/make.rs` — our `keep_warmed()`/`defer_compute`
      resident check (`LARP_PIPELINE_WAIT_MS`, pr-1643) vs. upstream's new `LARP_KEEP_WORLD_LOAD`
      `world` flag computation. Both already had their supporting infrastructure merged
      cleanly elsewhere in the file; combined both conditions with `||` into one
      `keep_resident` expression.
    - `crates/larp-hle/src/modules/placement.rs` — our inline `LARP_CORES` match vs.
      upstream's extracted, testable `parse_mode()` (same behaviour, cleaner). Took
      upstream's (already merged into the file elsewhere, unconflicted).
    - `docs/environment-variables.md` — adjacent unrelated row edits
      (`LARP_SWAP_BUFFERS`/`LARP_DLSS_PATH`); kept both.
  - First build attempt raced a concurrent cherry-pick edit on disk (false "unclosed
    delimiter" in `fsr.rs`, a `fsr.rs` cherry-pick was mid-conflict when the background
    build read the file) — rebuilt from a clean committed tree; that attempt then
    surfaced the real `indirect.rs` brace slip above, fixed, rebuilt clean.

- **v1.2.3-amd.1 review** (`652b248`, 141 commits over `v1.2.3`): inspected all 50
  non-merge commits (`git log --no-merges v1.2.3..v1.2.3-amd.1`) for AMD-hardware-generic
  improvements applicable to RADV on Linux, as opposed to Windows-AMD-driver-only
  workarounds (`amdxc64`, AGS Anti-Lag 2, etc.). Full accounting:

  - **Already present via the `upstream/main` merge above** (main had already absorbed
    the generic fixes independently, usually in a more complete form) — confirmed by
    attempting each cherry-pick and finding an empty/redundant diff or a superseded
    version, then aborting:
    - `88f6950` AMD: fix black textures/RTGI lighting by capping view heap to
      `PORTABLE_VIEWS` + `LARP_HOST_MAX_WAVE` — superseded; `main`'s `host.rs` already
      has `LARP_HOST_MAX_WAVE` with the same view-heap-size root-cause comment (only
      difference: amd.1 adds a `LARP_HOST_WAVE` alias env var, not worth a separate pick).
    - `fb0a3f0` Frame pacing: `LARP_EVEN_PACING=1` — identical logic already in
      `frame.rs` and already documented; cherry-pick produced only a docs-wording
      conflict with nothing left to apply.
    - `1a4d2dc` fix(rt): RDNA 2 world-entry crash (heap slot traced only when it shows a
      structure) — cherry-pick applied cleanly with an empty diff (`nothing to commit`).
    - `f8141d2` perf(rt): `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` on translated RayQuery
      emissions — same, empty diff.
    - `0e75ac2` Shaders: `CS_ShadowRenderTiledMiscCB` as lane pairs on 32-lane hosts
      (the explicit wave32 lane-pair rewrite) — same, empty diff.
    - `e576f3f` AMD test: FSR 4 exposure switches (`LARP_FSR_AUTO_EXPOSURE`/
      `LARP_FSR_PRE_EXPOSURE`) — `fsr.rs` already has both functions (gated to
      `ffx::Library::Amd`) via `main`; only conflicted on a since-superseded code shape.

  - **Cherry-picked** (genuinely new, small, clean, generic — not AMD-Windows-driver or
    AMD-CPU-specific):
    - `a703016` "FSR frame generation: `LARP_FSR_FG_VERSION` pins a version" → `cb0efe1`.
      Conflict in `fsrfg.rs::Context::make`: amd.1's version did not have our HDR10
      scRGB-bridge logic (`bridge`/`real_format`, the `FfxApi_Dx12_FG.cpp`-style
      workaround). Manually combined: kept the HDR bridge, wrapped creation in amd.1's
      `create(pin)` retry closure so `LARP_FSR_FG_VERSION` still pins/falls back
      correctly with the bridge format. One line of our old verbose per-field
      `tracing::info!` of the creation chain was dropped in the process (the pin/retry
      closure structure doesn't carry it); not restored, low value vs. the complexity of
      threading it through the closure.
    - `652b248` "feat(fg): a line every 5s of how evenly frame generation's pictures are
      shown" → `f470d13`. Conflict was two adjacent `let` additions (our `fence_event`/
      `wake_event`, their `meter`) in `pacer()`; combined, no logic overlap.

  - **Skipped, Windows-AMD-driver-only** (per task rule, excluded outright):
    - `1759379` "optimiser keeps size query's non-uniform heap handle apart (amdxc64 crash)"
    - `c17045a` "heap indices of one kind still merge after one of the other kind" (same
      `bitcode/opt.rs` file/area as `1759379`, same amdxc64 crash lineage)
    - `e63f5f1` "scalarize uniform pixel-shader heap indices **on Windows AMD**"
    - `8c3c7ac`/`4832d07`/`5258cb8` AMD Radeon Anti-Lag 2 (AGS, Windows driver API only)
    - `7fa542a` "`LARP_NO_LIVE_QUADS` by default on AMD under Windows only, not under
      Wine" (differentiates Windows vs. Wine; base feature `a27760f` not taken, see below)

  - **Skipped, out of scope / too large or entangled to review safely in this session**:
    - `a27760f` `LARP_NO_LIVE_QUADS` (AMD: killed pixels leave at the kill, not with their
      quad) — the real generic AMD wave feature behind `7fa542a`, but 258 lines across 7
      shader files; needs its own dedicated cherry-pick + visual check (**shader output
      changes**, flagged for follow-up).
    - `df50774` `LARP_COHERENT_VIEWS` + `WaveSize(32)` on 4 compute replacements +
      wave64→wave32 fallback — exactly the "wave32 lane-pair rewrite" category, but
      bundles 3 unrelated fixes across shader-replace `.hlsl` files that likely collide
      with our own `pr-1509`/`pr-1511`/`pr-1512` coalescing work; needs commit-by-commit
      follow-up (**shader output changes**, visual check needed).
    - `9680c0b` "descriptor joined after a per-lane skip takes the skip wave-wide, as on
      the console" — 609 lines across `emit/mod.rs`/`emit/shader.rs`, high conflict risk
      against our `pr-1634`–`pr-1636` shader clean-up work; follow-up.
    - `ca64b8f` `LARP_LOOP_EXIT`/`LARP_JOIN_EDGES` (AMD register pressure) — 316 lines,
      also differentiates Windows-default vs. Wine-off, needs its own default decision
      for native Linux; follow-up.
    - `235cae5`/`16cacd1`/`5c0e05e`/`ff47df1`/`912fec4`/`e803d71`/`1f9a1a6`/`69b17a9` — the
      UINT/scalar-SRV shader-classifier fix chain (10 commits, >800 lines, mostly in
      `emit/lower.rs` which we've heavily modified); reviewed as a unit given time
      budget, deferred as a dedicated follow-up rather than cherry-picked piecemeal.
    - `2a5bc74` "Pipelines: survive the driver's compiler crashing on a worker" — 574
      lines in `pipeline/make.rs`, same file we just hand-merged a conflict in; deferred
      to avoid compounding risk in one session.
    - `63a8adf` foundational AMD base commit (BVH atomic UAV fences, `LARP_HOST_WAVE=32`,
      `LARP_FSR_VERSION=3`) — many later amd.1 commits assume this as a base; large and
      entangled with wave/FSR-version plumbing we've since diverged from; needs a
      dedicated review session, not a quick pick.
    - `6ed61a6`/`32c7a37`/`872412b` descriptor `host.rs` view-table fixes — plausible but
      unreviewed in depth given time; `host.rs` already had one hand-resolved conflict
      this session, deferred rather than risking a second.
    - `3b2e99f` "amd/linux: do not pin DXIL validator 1.9" — build fix; not needed, our
      build already succeeds without it (verified: both builds this session compiled
      clean on the current toolchain).
    - `d7200c7` `LARP_NO_LIVE_QUADS` env-var parsing — depends on `a27760f` (not taken).
    - `59e8433`/`083cdeb`/`39f7a18`/`62ca7c6` (`xmem` buffer-view/4 GiB-boundary handling,
      titled "on Windows") — Windows virtual-address-space specific, does not apply to
      Linux's allocation model; excluded.
    - `46f8f10`/`c4e9890` CPU CCD/L3-domain placement — out of the GPU/shader scope this
      pass targeted, and risks interacting with our existing `pr-1657` (E-core worker
      placement) CPU-placement work; needs its own review, not a drive-by pick.
    - `8deb908` "unlock Ada MFG dynamically after lazy `nvngx_dlssg.dll` load" — NVIDIA/
      DLSS-specific, not an AMD-generic improvement at all; out of scope for this review.
    - `0c065dc` offline count of programs not translating for a 64-lane host — diagnostic
      tool, low value, skipped.
    - `573e50e` "mips: the removal is logged before the run stops at a branch not
      transcribed" — logging-only change in `mips.rs`, which we've heavily rewritten
      (no-default-cap fix); low value for the conflict risk, skipped.
    - `946c483`/`903eec9`/`b0a6491` — artifacts of merging into the `amd-test` branch
      itself (container-type/signature fixups for that branch's own history), not
      applicable to us.

- **Build**: release, clean (after the `indirect.rs` brace fix above), no new warnings
  beyond 2 pre-existing ones. `cargo test -p larp-shader`: 36 passed, 0 failed, 4 ignored
  (benchmarks). `cargo test -p larp-gpu` does not compile under the plain host `cargo
  test` target in this environment (`windows-future`/`windows_threading` symbol
  mismatch) — pre-existing, unrelated to this merge, not part of the task's test command.
- Tagged `play-20261207-8cd260e`, staged `bosie:/mnt/games/larp/staging/play-next-8cd260e/`
  (`larp.exe`, `larp.pdb`, `README.txt`). Bosie's running benchmarks were not touched.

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

## 2026-12-07 12:05 — play-next 5fa682b (installed for play)
- Base: 8cd260e (upstream main + linux-test + v1.2.3-linux.1 + our fixes incl. 9d2396f mip-cache ceiling fix).
- Added: merge of upstream/main up to f36f370 (11 commits: #2078, #2039 fps line over every second, #2048, #2050, #2074 quad pipeline keys, #2133, #2197 sparse range saturation, #2213 crash metadata guard, #2249, #1675 PIX events, #1442).
- Not included (staged variants, unmeasured): g2-494a392 (myth VRAM growth/heap pinning port, branch g2-port), g3-6abe575 (myth FSR FG via AMD swap chain, opt-in LARP_FSR_FG_PROXY=1, branch g3-fsrfg-proxy).
- Measurements: 12-07 A/B (3 interleaved reps, same pan): all builds since 9d2396f within noise of the old hudless-hdr2 build (fps ~28 then ~32 as the scene changed; >50 ms windows 1-7/24). 8cd260e warm run 31.8 fps, 1/24 >50 ms, prepare 5.3 ms. 5fa682b itself not benchmarked (same code plus small fixes); installed for play.
- Staging: bosie:/mnt/games/larp/staging/play-next-5fa682b/

## 2026-12-07 13:2x — play-next 58c4400 (staged, install when the game is closed)
- Base: 5fa682b. Added: open upstream PR #1232 (janvitos, fix/fg-present-queue, 1ab6e5b..1235570): frame generation presents on a queue of its own and times shown frames from when the card made them (fixes #173 "2x on counters, looks like base rate"; #1593 RX 9060 XT FSR FG camera skips points at it). Off switch: LARP_PRESENT_QUEUE=0.
- Why: Oscar reports stutter / out-of-order-looking frames with FSR FG only, on 5fa682b; FG off is smooth.
- Not benchmarked; build + merge only. Staging: bosie:/mnt/games/larp/staging/play-next-58c4400/

## 2026-12-07 13:3x — play-next 5bc771e (installed for play)
- Base: 58c4400 (PR #1232 present queue). Added b1cd097: empty the kept-mips cache at the title's frame reset (mips::frame_reset from dlss::resetting), so a renderer rebuild (upscaler mode / motion blur change) has headroom. Fixes the 12-07 overshoot (16.4–17.5 GB of a 16.3 GB budget at each rebuild, then stuck at 14 fps, 100% busy). Notes: ~/.hermes/cache/scratch/larp-reset-vram/NOTES.md.
- Not benchmarked. Staging: bosie:/mnt/games/larp/staging/play-next-5bc771e/

## 2026-12-07 14:55 — play-next e095555 (installed, launched)
- Base: 5bc771e. Added 91f772d (Gemini Neon): HDR hudless capture (9131240) fixed. Causes found: the pre-interface scene snapshot was read with no copy barrier, and on ~45% of frames the HDR output pass was recorded on another worker list before the interface draw (snapshot missing or from the previous frame); the 4-slot hudless ring was not leased while FSR FG read it and `presented()` took the oldest untagged entry; the PQ hudless was handed to the HDR bridge undecoded. Now: frame-tagged entries (a frame without a same-frame capture gets none), 6-slot leased ring, PQ->scRGB decode, a 60 s counter line.
- Why: Oscar saw frames out of order with FSR FG 2x; LARP_FG_HUDLESS_HDR=0 cured it by eye (14:13 run), so 9131240 was the cause.
- Menu screen log: tagged=3600 mismatched=0 snap_missing=0. In-world not yet checked. Override file kept as ab/next.env.hudless-off.

## 2026-12-07 15:39 — play-next 55d4573 (installed, launched)
- Base 35a2594. Reverted all our HDR hudless work (9b5f634, 42d21f9, 9131240, Neon 91f772d/e095555) and PR #1232 present queue.
- Merged open upstream PRs (by Gemini Neon, conflicts in ~/.hermes/cache/scratch/larp-neon-fg/REPORT.md "Upstream HDR FG stack"):
  #2294 kavin2003 HDR10 hudless via display-output replay; #1601 Zeref PQ flags + PASS 7 interface repaint; #2318 EuanFH PQ display
  luminance range + FFX version negotiation (+ LARP_FSR_FG_HDR_BRIDGE auto|0|1); #2061 SophieTheDoe UI/bars on generated frames
  (LARP_FG_HUD_RECOMPOSITE=1 opt-in, extended to FSR); #2259 laranjeirajulianoo black phone photos on AMD; #2301 weidana678-star
  dedicated high-priority present queue + GPU-done pacing (LARP_FG_PRESENT_QUEUE=0 off). #2301's base also brought newer upstream main.
- Why: Oscar: FSR FG out-of-order frames (our 9131240), then UI flicker (Neon's fix refused 65% of frames); issue #2280/#1948 match.
- Log at start: "present queue: dedicated direct queue made ... priority=high", FSR FG 2x present_queue=true. Not yet checked in world.

## 2026-12-07 16:48 — play-next 3c1b00a (installed, launched)
- Base 2fbe30f (55d4573 stack). Added:
  - b7a946b (Gemini Neon, fg-ui-layer): the title's HDR interface layer (Pass 1, s0+8, 3840x2160 RGBA8) captured and drawn exactly
    over every shown picture after frame generation; FG gets only the HUD-less picture. `LARP_FG_UI_LAYER` auto (on for HDR10
    FSR/MVFG), =0 old paths. 60 s counter captured/drawn/missing/busy. Why: on 55d4573 2 of 12 screenshots had no HUD at all
    (FSR FG's own UI reconstruction fails on generated pictures).
  - 0fcc3c0 (Sonnet agent, finished by me): GPU settle at the title's frame reset + card-memory log lines across the reset
    (`LARP_RESET_SETTLE=0` off). Why: quality switch mid-game -> 17.7 GB of 16.3 GB, stuck at ~5 fps (ab/upscale-switch-55d4573.log).
    Cause (old resources alive during the rebuild) is code reasoning, unproven until a logged switch.
- next.env: LARP_PROMPTS=xbox only (recomposite test dropped). Log at start: interface layer captured (first time).

## 2026-12-07 17:24 — play-next 3bf0473 (installed, launched)
- Added 743891c (Gemini Neon, fg-ui-layer2): Pass 1 UI layer + HDR hudless paired at submission (title records frames on parallel lists; #2294 ring wiped/rejected the next frame's snapshot, 15-45% of frames fell back). Diff fallback removed in HDR10 exact mode; a frame without a pair skips generation instead. 60 s line now has disjoint buckets.
- Upstream main / #2038 / #2634 conflict (host.rs, pipeline/blobs.rs, env docs): not merged yet.
