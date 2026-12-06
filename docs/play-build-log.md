# play branch build log

One entry per staged build on `play-next`. Newest on top.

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
