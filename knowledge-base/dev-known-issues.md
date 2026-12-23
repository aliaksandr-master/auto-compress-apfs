# Known issues and platform facts

Small gotchas that shaped the design or cost time while running the tool. One block per issue.

## ditto never compresses files of 16 KiB or less

**Symptom**: after a first run most `.venv` files (small `.py`) stay uncompressed and land in the
incompressible cache; the run spent most of its time copying them through ditto.
**Cause**: `ditto --hfsCompression` leaves files of 16384 bytes or less uncompressed, whatever the
content (measured 2026-10-09: 16383 and 16384 bytes plain, 16385 bytes and up compressed; real 9-16 KB
`.py` files plain even when copied one by one). There is no ditto option to change it.
**Action**: default `min_size = 16385`, so such files are never sent to ditto. Compressing them would
need a native decmpfs writer or a non-Apple tool, both out of scope.

## Every process spawn can cost hundreds of milliseconds

**Symptom**: one ditto call per file makes a run of 100k+ files take hours.
**Cause**: on a machine with an endpoint security agent each exec is scanned; measured 2026-10-08
~258 ms even for `/usr/bin/true`, while one `ditto` call with 500 sources took 0.88 s.
**Action**: ditto always runs in batches (many sources into one staging dir). Keep it that way; never
add a per-file subprocess on the hot path.

## Batches must not mix names that differ only by case

**Symptom**: one file got another file's bytes in a staging dir (found in review, reproduced).
**Cause**: the data volume is case- and normalization-insensitive; `ditto -- a/README b/readme st/`
exits 0 and leaves one entry `st/README` with b's content.
**Action**: batches key basenames by their lowercase form, and a staged inode shared by two files
of a batch is never committed (both are retried alone). Keep both defenses.

## Downloads (TCC): who needs the permission

**Symptom**: `no access to ~/Downloads ... Operation not permitted` although Full Disk Access looks
granted.
**Cause**: macOS checks the responsible process. Run from a terminal, that is the terminal app, not
this binary; under launchd it is the binary itself. A "Full Disk Access" row under the app in
Privacy & Security > Files and Folders was seen while `ls ~/Downloads` in that app still failed.
**Action**: check with `/bin/ls ~/Downloads` in the same terminal first. If it fails, toggle the
terminal in Full Disk Access (or `tccutil reset SystemPolicyDownloadsFolder com.apple.Terminal`
and allow the prompt), then quit and reopen the terminal. The scheduled run needs Full Disk Access
for the release binary separately. Hypothesis: a new ad-hoc signature after a rebuild may need the
grant again. Fact (2026-11-03): the first scheduled run after `make install` moved the symlink to
`release/installed/auto-compress-apfs` logged `no access to ~/Downloads` for that path, so a new
binary path needs its own grant. That run also logged nothing from 09:00:08 to 09:28:32, and the
`no access` line came first after the gap (hypothesis: the run waited on a TCC prompt nobody
answered; tccd logs did not confirm it).
**Diag**: terminal runs and the scheduled run write to the same `auto-compress-apfs.log`, so the
latest `no access` lines may come from a terminal run only. To judge the scheduled run, read the
lines stamped at its start time (`grep 'T09:0'`): `compressed .../Downloads/...` there means the
binary has access.

## Clones keep compression; uv venvs are clones

**Fact**: `cp -c` (clonefile) of a compressed file yields a compressed file (same decmpfs type), and
writing to the clone leaves the original intact (checked 2026-10-08). uv's default `link-mode` on
macOS is `clone` (`uv help sync`, uv 0.12.17), so a venv shares blocks with `~/.cache/uv`.
**Action**: compress `~/.cache/uv` too; venvs created afterwards clone already-compressed files.
Compressing only the venv un-shares its blocks from the cache.

## Paths that cannot be written fail every run

**Symptom**: daily `ERROR(perm)` lines for the same files.
**Cause**: some caches keep files and dirs read-only (Go's module cache under `~/go/pkg/mod`,
hypothesis: some unpacked wheels); the swap needs write access to the parent dir and the tool never
chmods.
**Action**: expected; drop such patterns from the config if the lines are unwanted.
**Seen (2026-11-03)**: 72 `parent dir not writable (rename failed: Operation not permitted)` lines,
all inside an app bundle staged by an updater
(`~/Library/Caches/com.openai.codex/org.sparkle-project.Sparkle/Installation/.../ChatGPT.app`).
Hypothesis: macOS app-bundle protection refuses the rename. The name pattern
`org.sparkle-project.Sparkle` in `exclude` skips such staging dirs in every cache (preview: 72
files before, 0 after).

## ditto on macOS 27 clones instead of compressing

**Symptom**: `ditto --hfsCompression` copies a file but the copy is not compressed.
**Cause**: since macOS 27 ditto clones files by default (`cloneFiles`), and a clone keeps the
source's (uncompressed) storage.
**Action**: `compress --apply` first runs a probe (`ditto-probe.txt` next to the config, compressed
into `ditto-probe.out/`, recreated every run) with the args it will use; when the probe copy is not
compressed, the run stops with a warning instead of swapping uncompressed copies. The args that
passed are cached in `ditto-args.txt`.

## Endpoint security may flag `install-launchd`

**Symptom**: right after `install-launchd`, an endpoint security agent (seen with SentinelOne)
kills the process tree that ran it or quarantines the binary.
**Cause**: behavioural rule "unsigned process adds a property list to `~/Library/LaunchAgents`"
(persistence). The release binary is ad-hoc signed.
**Action**: run `install-launchd` from a terminal, not from a build tool or agent; or add an
exclusion for the folder holding the binary. Tests never write a plist below a
`Library/LaunchAgents` path (`ACZ_LAUNCH_AGENTS_DIR`).

## Pipeline tests can run a stale debug binary

**Symptom**: after `cargo package` / `cargo publish --dry-run`, `tests/pipeline.rs` keeps failing
on behaviour the source no longer has; the binary under `target/debug` predates the last edit.
**Cause**: hypothesis: the packaging build leaves a fingerprint that makes cargo treat the old
binary as fresh. The stale binary itself was observed (2026-10-20).
**Action**: `cargo clean -p auto-compress-apfs`, then `make test` again.

## Time Machine sticky exclusion without tmutil

**Symptom**: `tm-exclude` must exclude directories from Time Machine without executing anything
but ditto; how the attribute behaves was unknown.
**Facts** (verified 2026-11-02 on macOS 27): the sticky exclusion is the xattr
`com.apple.metadata:com_apple_backup_excludeItem`, a 61-byte binary plist holding the string
`com.apple.backupd` (what `tmutil addexclusion` writes). `fsetxattr` on a directory fd opened
`O_RDONLY | O_NOFOLLOW | O_DIRECTORY` works; `XATTR_CREATE` makes a second write fail with
`EEXIST` (so an existing exclusion is never replaced); `XATTR_NOFOLLOW` on an fd call fails with
`EINVAL`. `tmutil isexcluded` reports a directory with the written value as `[Excluded]`.
**Action**: undo by hand with `tmutil removeexclusion <path>`; the tool never removes one.

## Not every gitignored directory is rebuildable

**Symptom**: when choosing `[tm_exclude]` patterns, "ignored by git" looked like "safe to drop
from backups".
**Cause**: project scratch dirs such as `.var` hold build output next to local data (database
backups, client reports, exports), and a name like `target` also occurs as a source directory
(a crate's `src/target`, e2e fixtures, ESP-IDF examples).
**Action**: check a `target` dir for `CACHEDIR.TAG` or `.rustc_info.json`, inspect `.var`-like
dirs before matching them, and run `tm-exclude` without `--apply` first.

## Reading a directory can fail with EINTR

**Symptom**: one daily run logged `WARN cannot read dir ~/Downloads: Interrupted system call (os
error 4)` (2026-10-31) and skipped that whole subtree for the day.
**Cause**: hypothesis: a signal interrupted the directory read; the walk did not retry on EINTR.
**Fix**: `walk::read_retrying` reads the whole listing up front and starts over when the open or
an entry read returns `Interrupted`, at most 3 attempts; only then is the directory logged as
unreadable.

## decmpfs facts behind `verify = "extended"`

**Symptom**: none; these are measured facts (macOS 27.2, 2026-11-02) that the extended verify
relies on, worth re-checking on a new macOS.
**Cause / facts**:
- `ditto --hfsCompression` writes only decmpfs type 8 (LZVN in the resource fork), never inline;
  an incompressible block is stored raw with a `0x06` prefix. The applesauce backend writes type 11
  (inline) or 12. applesauce-core with the `lzfse` + `lzvn` features decodes all of them
  byte-identically to a kernel read.
- `F_NOCACHE` does not help to read a compressed file cold: the pages land in the cache anyway.
  Right after ditto no page of the copy is cached, so the plain compare already decodes it through
  the kernel. To force a fresh decode later (post-swap check), `mmap` + `msync(MS_SYNC|MS_INVALIDATE)`
  on a read-only mapping evicts the pages; the compressed flag stays.
- `setxattr` of `com.apple.ResourceFork` on a `UF_COMPRESSED` file makes the kernel decompress
  the file (flag cleared, data kept): stored data of a compressed file cannot be tampered with
  from userspace, so tamper tests use files without the flag.
- `F_FULLFSYNC` (std `sync_all` on macOS) costs ~4 ms per file, a plain `fsync` ~0.13 ms.
**Action**: a new decmpfs type from a future ditto fails every file in extended mode; the startup
probe reports it once ("ditto copies cannot be verified independently"); `verify = true` is the
fallback until a decoder exists.

## `dedup`: freed space shows up only after snapshots go

**Symptom**: `dedup --apply` reports `freed≈14.2 GiB`, but `df` barely moves.
**Cause**: the replaced files' old blocks are still referenced by Time Machine local snapshots
(fact, checked 2026-11-02: after the snapshots were deleted, used space dropped from 847G to 812G).
Already-cloned files (equal `ATTR_CMNEXT_CLONEID`) are counted as `already_shared` and free nothing.
**Action**: expect the space after the next snapshot expiry, or delete local snapshots with
`auto-compress-apfs tmachine-clean --apply` (run by the owner only, never during development). Spot-check a few deduped pairs with `cmp`.
The same holds for `cargo-clean` and for any deletion: on 2026-11-17 a run freed 125 GiB while
free space stayed at ~113 GiB; `tmutil thinlocalsnapshots / 600000000000 4` (owner) removed two
local snapshots and free space rose to 614 GiB (fact, `df`). A Time Machine exclusion does not
keep data out of local snapshots (hypothesis). First check on "space does not come back":
`tmutil listlocalsnapshots /`; `dust` cannot see what snapshots hold.
On macOS 27.2.1 `tmachine-clean --apply` deleted both snapshots without root, and free space went
from 83 to 153 GiB within minutes, 0.4 GiB of it before the command ended (fact, 2026-12-23).

## A large `dedup --apply` can rotate its own log away

**Symptom**: fewer `deduped` lines in the log than the summary counts.
**Cause**: with `log_keep = 1` one big run outgrows the log size limit and the rotation drops the
earliest lines (fact, observed 2026-11-02 on a run of 2578 replacements).
**Action**: raise `log_keep` before a first large dedup run if the per-file lines matter; the
`dedup_summary` line is always written last.

## `dedup` streak: only the target's own rewrite counts

**Symptom**: a deduped file loses its clone sharing every day, yet it never reaches the quarantine;
or the opposite worry, a file quarantined although nothing rewrote it.
**Cause**: the streak in `dedup.tsv` grows only when the target's own identity (dev, ino, ctime of
the clone taken from the open fd at swap time) changed since the last run day. A rewritten
*reference* also breaks the sharing, but the target is innocent there, so it must not count
(`dedup_rewritten_reference_does_not_quarantine_the_target`). Only unrestricted `dedup --apply`
runs (no `--config`) move run days, prune rows or touch streaks, and a streak is current only when
the row was last found rewritten today or on the previous run day (`state::streak_current`).
**Action**: to see why a file is or is not quarantined, compare its `dedup.tsv` identity with
`stat -f '%d %i %c'` of the file; a narrowed run never explains a streak change.

## `cargo-clean` preview holds every profile's `.cargo-lock`

**Symptom**: `run --apply` prints dozens of `SKIPPED ...: a build holds .cargo-lock` lines although
no build is running.
**Cause**: `cargo-clean` takes the `.cargo-lock` of every profile even in a preview. Since 0.4.2 it
holds them per target (collect, plan, apply, release), not for the whole pass, so the window is
shorter but still there. A second run started meanwhile (a preview
in another terminal, an agent verifying an install) makes the first one skip those profiles.
**Action**: run one `cargo-clean`/`run` at a time; verify an install with `--version` or `cmp` of the
binaries, not with a real-data preview.

## A dropped flock can stay held for a moment in tests

**Symptom**: `cargo_clean::tests::every_lock_file_counts` failed once in a full `cargo test`: the
profile lock was still busy right after the test dropped its own lock file handle.
**Cause** (hypothesis, not reproduced): flock belongs to the open file, and a child forked by a
concurrent test shares it until its exec closes the descriptor.
**Action**: the test retries `lock_profile` for up to 2 s after the drop. Production code is not
affected: it only try-locks and reports a busy profile.

## No fuzz targets and no benchmarks

**Symptom**: the Rust audit scores fuzz 0 and has no `benches/`.
**Cause**: cargo-fuzz and criterion reach the code only through a library target, and this crate is a
binary whose modules are `pub(crate)`.
**Action**: a deliberate exception (owner, 2026-11-11). The pure decoders and helpers are covered by
proptest properties instead (`src/sys.rs`, `src/config.rs`, `src/applesauce.rs`, `src/progress.rs`).
Revisit if a library target appears for another reason.

## `cargo-clean` misses a target dir no manifest names, or one without the tag

**Symptom**: the disk fills with Cargo builds although `cargo-clean` runs daily; the log shows few
`target dirs` and frees little. Seen 2026-11-11: about 550 GiB of build output, 1.7 GiB freed.
**Cause**: until 0.4.2 target dirs were found only through `Cargo.toml` and `.cargo/config.toml`,
and a dir without Cargo's `CACHEDIR.TAG` was skipped silently. `CARGO_TARGET_DIR` set in a Makefile
or by an agent (`target/dev-stand/<name>`, `.var/<name>`) was invisible, and a target whose tag was
lost (`tp-inventory/target`) too.
**Action**: since 0.4.2 tagged dirs are found by their tag (walk + levels below a found target,
1-2 in 0.4.2, up to 8 since the next release; a tag deeper than 8 below the nearest found target is
still missed) and an untagged named target is a `WARN ... no Cargo CACHEDIR.TAG`. For such a WARN on a real
Cargo target, copy the tag file from any other target into it.

## Cargo 1.100 build-dir layout: units in `build/<pkg>/<hash>`

**Symptom**: `cargo-clean` frees nothing in targets built by Cargo 1.100; a profile with only
`build`, `incremental` and lock files (no `.fingerprint`, no `deps`) is not even locked.
**Cause**: Cargo 1.100 moved intermediate artifacts to `build/<pkg>/<hash>/{fingerprint,out,run}`
(Cargo CHANGELOG 1.100, #17354; "not a stable interface"). Up to 0.4.2 a profile was recognised only
by `.fingerprint` and units only in the legacy layout.
**Action**: since the next release a profile is also one with new-layout units plus a Cargo lock
file, and a `build/<pkg>/<hash>` dir is a unit deleted whole. A unit dir holding an entry other than
`fingerprint`, `out`, `run` is kept with `WARN ... unknown entry in a Cargo build unit`: check
whether Cargo changed the layout again before widening the list. Lock check against a real build:
`cargo test --test pipeline a_running_cargo_build_holds_a_profile_lock -- --ignored` (passed
2026-11-17, cargo 1.100.0: the target is SKIPPED with "a build holds" during the build script).

## The agent stops running after a reboot: macOS blocks it in the background

**Symptom**: no run at 09:00 for days; `launchctl print` does not find the agent; a manual
`install-launchd` works and starts a run at once (`RunAtLoad`, no run yet that day).
**Cause**: the background item is switched off in System Settings > General > Login Items &
Extensions. It is listed as `sh`, the program the plist starts. macOS then does not load the agent
at login, while `launchctl bootstrap` still does (fact, macOS 27.2.1, 2026-12-23: no runs from
2026-12-20 on after the reboot of 2026-12-19; `backgroundtaskmanagementd` logs
`disposition=[enabled, disallowed, notified]`). Who switched it off is unknown.
**Action**: allow `sh` there. `check-launchd` reports an unloaded agent and one that last ran
before yesterday. The block itself is visible without root through
`SMAppService.statusForLegacyPlist(at:)` (2 = requires approval; tried from Swift); the tool does
not call it, since that needs Objective-C FFI.

## Many targets can exhaust the open-file limit under launchd

**Symptom**: `ERROR cannot open journal .../removed.tsv: Too many open files (os error 24); nothing
was changed`, and `cargo-clean tm_exclude ... errors=<all targets>`.
**Cause**: launchd starts the agent with `maxfiles` 256 (`launchctl limit maxfiles`). 0.4.1 held
the lock files of every profile of every target at once; 60 targets went past the limit.
**Action**: fixed in 0.4.2 (one target at a time). Reproduce with `ulimit -n 64` on a temp tree of
40 targets; an interactive shell has a higher limit and hides it.
