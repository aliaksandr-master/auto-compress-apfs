//! `cargo-clean`: Cargo projects are found by their `Cargo.toml` below the `[cargo_clean]`
//! roots; each manifest gives its workspace and so its target dir (or `build.target-dir` /
//! `build.build-dir` of the Cargo config), kept only with Cargo's `CACHEDIR.TAG`. There the
//! build units nobody rebuilt for `max_age_secs` are deleted, the rest stays, so the next build
//! only rebuilds what was removed. A unit is a `.fingerprint/<name>-<hash>` directory of a
//! profile directory (`target/<profile>` or `target/<triple>/<profile>`) together with
//! `build/<name>-<hash>` and every `deps` entry carrying `-<hash>`; in the build-dir layout of
//! Cargo 1.100 it is a whole `build/<pkg>/<hash>` directory (`fingerprint`, `out`, `run`), one
//! with any other entry kept and reported. A unit is kept when it was modified (files in
//! `deps`/`build` also: read) within the window, or when a kept unit of any profile of the
//! target was built against it (its fingerprint JSON names it), across both layouts. Orphan
//! `deps` entries, new-layout unit dirs without `fingerprint` and `incremental/<name>-<hash>`
//! directories are aged by themselves. Top-level files of a profile (the final binaries) stay
//! unless `KeepFinal` lets them go, and nothing reached via a symlink is touched. A
//! target with a profile whose Cargo lock another process holds (a build in progress) is
//! skipped; the locks taken are held until the deletes are done, so a build started meanwhile
//! waits.

use crate::walk::{Matched, Matcher};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The signature line of the Cache Directory Tagging Specification.
const CACHEDIR_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// Whether `dir` holds the `CACHEDIR.TAG` Cargo writes into a target directory.
pub(crate) fn is_cargo_target(dir: &Path) -> bool {
    let Ok(f) = File::open(dir.join("CACHEDIR.TAG")) else {
        return false;
    };
    let mut text = String::new();
    // The tag is a few lines; more is not Cargo's.
    if f.take(4096).read_to_string(&mut text).is_err() {
        return false;
    }
    text.starts_with(CACHEDIR_SIGNATURE) && text.contains("cargo")
}

fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// Child directories (never through a symlink), sorted.
fn child_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// Whether `s` is 16 lowercase hex digits (a Cargo unit hash).
fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `p` is a unit of the build-dir layout of Cargo 1.100: a real directory
/// `build/<pkg>/<16 hex>` holding a real `fingerprint` directory.
fn is_unit_dir(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(is_hex16)
        && is_real_dir(p)
        && is_real_dir(&p.join("fingerprint"))
}

/// Whether `d/build/<pkg>` holds a unit of the new layout for some real directory `<pkg>`.
fn has_new_units(d: &Path) -> bool {
    child_dirs(&d.join("build"))
        .iter()
        .any(|pkg| child_dirs(pkg).iter().any(|h| is_unit_dir(h)))
}

/// Whether `d` is a profile directory: it holds `.fingerprint` (the legacy layout), or units of
/// the new layout together with one of Cargo's lock files (without the lock a directory that
/// merely looks like one, whose top-level files would go as finals, is not taken).
fn is_profile(d: &Path) -> bool {
    is_real_dir(&d.join(".fingerprint"))
        || (has_new_units(d)
            && LOCK_NAMES
                .iter()
                .any(|n| fs::symlink_metadata(d.join(n)).is_ok_and(|m| m.is_file())))
}

/// The directories at a profile position of a target that hold `.fingerprint` or new-layout
/// units (with or without a lock file): one or two levels down, and below a tagged child that
/// holds a profile itself (a nested target such as `target/rust-analyzer`, whose host profile
/// the target takes) also `<child>/<triple>/<profile>`, so its cross profiles join the graph
/// and locks of the same target. A tagged child holding no profile of its own (only nested
/// targets, `target/<dir>/<target>/<profile>`) gets no third level, and a `<child>/<c>` with
/// profiles one level deeper still (a nested target with its own cross profiles) is skipped.
fn profile_candidates(target: &Path) -> Vec<PathBuf> {
    let like = |d: &Path| is_real_dir(&d.join(".fingerprint")) || has_new_units(d);
    let mut out = Vec::new();
    for d in child_dirs(target) {
        if like(&d) {
            out.push(d);
            continue;
        }
        let (own, rest): (Vec<PathBuf>, Vec<PathBuf>) =
            child_dirs(&d).into_iter().partition(|c| like(c));
        let nested = !own.is_empty() && is_cargo_target(&d);
        out.extend(own);
        if nested {
            for c in &rest {
                let (own, deeper): (Vec<PathBuf>, Vec<PathBuf>) =
                    child_dirs(c).into_iter().partition(|p| like(p));
                // A nested target with cross profiles of its own (`<c>/<triple>/<profile>`) is
                // not taken in part: it stays refused, uncleaned.
                if !deeper.iter().any(|y| child_dirs(y).iter().any(|p| like(p))) {
                    out.extend(own);
                }
            }
        }
    }
    out
}

/// Profile directories of a target (see `is_profile` and `profile_candidates`).
pub(crate) fn profile_dirs(target: &Path) -> Vec<PathBuf> {
    profile_candidates(target)
        .into_iter()
        .filter(|p| is_profile(p))
        .collect()
}

/// The lock files Cargo holds in a profile directory during a build.
const LOCK_NAMES: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// Takes every Cargo lock file present in a profile without waiting. `Err`: another process
/// holds one, one cannot be opened, or there is none (not a profile Cargo built).
pub(crate) fn lock_profile(profile: &Path) -> Result<Vec<File>, String> {
    let mut held = Vec::new();
    for name in LOCK_NAMES {
        let path = profile.join(name);
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        match f.try_lock() {
            Ok(()) => held.push(f),
            Err(fs::TryLockError::WouldBlock) => return Err(format!("a build holds {name}")),
            Err(fs::TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", path.display()));
            }
        }
    }
    if held.is_empty() {
        return Err("no Cargo lock file".into());
    }
    Ok(held)
}

/// Modification time, and with `atime` for a file also its access time; never a directory's
/// access time (listing it, as this tool, Spotlight or a backup do, moves it).
fn used(m: &Metadata, atime: bool) -> SystemTime {
    let t = |s: i64, ns: i64| {
        SystemTime::UNIX_EPOCH
            + Duration::from_secs(s.max(0).unsigned_abs())
            + Duration::from_nanos(ns.max(0).unsigned_abs())
    };
    let modified = t(m.mtime(), m.mtime_nsec());
    if m.is_dir() || !atime {
        modified
    } else {
        modified.max(t(m.atime(), m.atime_nsec()))
    }
}

/// Newest use of `p` and, for a directory, of its direct children. Unreadable counts as now:
/// what cannot be aged is kept.
fn newest_use(p: &Path, atime: bool) -> SystemTime {
    let Ok(m) = fs::symlink_metadata(p) else {
        return SystemTime::now();
    };
    let mut newest = used(&m, atime);
    if m.is_dir() {
        let Ok(rd) = fs::read_dir(p) else {
            return SystemTime::now();
        };
        for e in rd {
            match e.and_then(|e| e.metadata()) {
                Ok(cm) => newest = newest.max(used(&cm, atime)),
                Err(_) => return SystemTime::now(),
            }
        }
    }
    newest
}

/// The `<hash>` of `<name>-<hash>`: 16 lowercase hex digits after the last `-`.
fn unit_hash(name: &str) -> Option<&str> {
    let (_, h) = name.rsplit_once('-')?;
    is_hex16(h).then_some(h)
}

/// The unit hash in a `deps` entry name: `-<16 hex>` followed by `.` or the end.
fn deps_hash(name: &str) -> Option<&str> {
    let mut rest = name;
    while let Some(i) = rest.find('-') {
        let after = &rest[i + 1..];
        if let Some(h) = after.get(..16)
            && is_hex16(h)
            && matches!(after.as_bytes().get(16), None | Some(b'.'))
        {
            return Some(h);
        }
        rest = after;
    }
    None
}

/// Entries of `dir` with UTF-8 names, sorted; nothing when `dir` is not a real directory (a
/// symlinked `deps`, `build` or `incremental` is never entered).
fn names(dir: &Path) -> Vec<(String, PathBuf)> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    let mut out: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect();
    out.sort();
    out
}

/// The fingerprint hashes a unit's fingerprint dir stores: files holding 16 hex digits, the
/// little-endian bytes of the u64 its dependents' JSON names.
fn own_fingerprints(fp: &Path) -> Vec<u64> {
    names(fp)
        .into_iter()
        .filter(|(n, _)| !n.contains('.') && !n.starts_with("dep-") && !n.starts_with("output-"))
        .filter_map(|(_, p)| {
            let m = fs::symlink_metadata(&p).ok()?;
            if !m.is_file() || m.len() > 64 {
                return None;
            }
            let text = fs::read_to_string(&p).ok()?;
            let text = text.trim();
            if text.len() != 16 {
                return None;
            }
            let mut bytes = [0u8; 8];
            for (k, b) in bytes.iter_mut().enumerate() {
                *b = u8::from_str_radix(text.get(2 * k..2 * k + 2)?, 16).ok()?;
            }
            Some(u64::from_le_bytes(bytes))
        })
        .collect()
}

/// The fingerprint hashes of the dependencies a unit's fingerprint JSON lists: the last number
/// of every `[pkg, "name", public, fingerprint]` in its `"deps"` array. `None`: not parseable.
fn json_deps(text: &str) -> Option<Vec<u64>> {
    let start = text.find("\"deps\":[")? + "\"deps\":[".len();
    let mut out = Vec::new();
    let (mut depth, mut in_str, mut esc) = (1u32, false, false);
    let mut token = String::new();
    for c in text[start..].chars() {
        if in_str {
            match (esc, c) {
                (true, _) => esc = false,
                (false, '\\') => esc = true,
                (false, '"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '[' => {
                depth += 1;
                token.clear();
            }
            ',' => token.clear(),
            ']' => {
                if depth == 2 {
                    out.push(token.trim().parse().ok()?);
                }
                depth -= 1;
                if depth == 0 {
                    return Some(out);
                }
                token.clear();
            }
            _ if depth == 2 => token.push(c),
            _ => {}
        }
    }
    None
}

struct Unit {
    /// Its fingerprint directory (named in errors).
    fp: PathBuf,
    /// What goes when it is stale: legacy `.fingerprint/<name>-<hash>`, `build/<name>-<hash>`
    /// and its `deps` entries; new layout its `build/<pkg>/<hash>` directory alone.
    paths: Vec<PathBuf>,
    fresh: bool,
    fingerprints: Vec<u64>,
    /// Fingerprints of the units it was built against; `None`: a JSON was not parseable.
    uses: Option<Vec<u64>>,
}

impl Unit {
    /// The unit whose fingerprint directory is `fp`, reading its own fingerprints and the
    /// dependencies its JSON files list.
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "cargo names its fingerprint json files with a lowercase `.json`"
    )]
    fn new(fp: PathBuf, paths: Vec<PathBuf>, fresh: bool) -> Self {
        // An unlistable fingerprint dir reads as "not parseable", not as "no dependencies".
        let uses = fs::read_dir(&fp).ok().and_then(|_| {
            names(&fp)
                .into_iter()
                .filter(|(n, _)| n.ends_with(".json"))
                .try_fold(Vec::new(), |mut acc, (_, p)| {
                    acc.extend(json_deps(&fs::read_to_string(p).ok()?)?);
                    Some(acc)
                })
        });
        Self {
            fingerprints: own_fingerprints(&fp),
            fp,
            paths,
            fresh,
            uses,
        }
    }
}

/// The entries Cargo 1.100 puts into a new-layout unit directory; any other one (the layout is
/// not a stable interface) keeps the unit.
const UNIT_ENTRIES: [&str; 3] = ["fingerprint", "out", "run"];

/// Whether `name` is one of `UNIT_ENTRIES` (a name that is not UTF-8 never is).
fn is_unit_entry(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| UNIT_ENTRIES.contains(&n))
}

/// What one profile adds besides its units.
#[derive(Default)]
struct ProfileRest {
    /// `deps` entries whose hash names no legacy unit there, by hash.
    deps: HashMap<String, Vec<PathBuf>>,
    /// New-layout unit directories without a fingerprint not used since the cutoff.
    orphans: Vec<PathBuf>,
    /// New-layout unit directories kept for an entry Cargo 1.100 does not write.
    unknown: Vec<PathBuf>,
}

/// Adds the units of one profile to `units`, of both layouts: legacy
/// `.fingerprint/<name>-<hash>` (with `build/<name>-<hash>` and the `deps` entries of the hash)
/// and new `build/<pkg>/<hash>` (holding `fingerprint`, `out` and for a build script run `run`).
fn profile_units(
    profile: &Path,
    keep_all: bool,
    cutoff: SystemTime,
    units: &mut Vec<Unit>,
) -> ProfileRest {
    let mut rest = ProfileRest::default();
    for (name, p) in names(&profile.join("deps")) {
        if let Some(h) = deps_hash(&name) {
            rest.deps.entry(h.to_owned()).or_default().push(p);
        }
    }
    for (name, fp) in names(&profile.join(".fingerprint")) {
        let Some(hash) = unit_hash(&name) else {
            continue;
        };
        if !is_real_dir(&fp) {
            continue;
        }
        // A package dir of the new layout that happens to look like `<name>-<hash>` is not it.
        let build = Some(profile.join("build").join(&name)).filter(|b| {
            is_real_dir(&profile.join("build"))
                && fs::symlink_metadata(b).is_ok()
                && !child_dirs(b).iter().any(|h| is_unit_dir(h))
        });
        let unit_deps = rest.deps.remove(hash).unwrap_or_default();
        // This tool reads the fingerprint files (moving their access time): only their
        // modification time counts. `deps` and `build` are never read here.
        let newest = std::iter::once(newest_use(&fp, false))
            .chain(unit_deps.iter().chain(&build).map(|p| newest_use(p, true)))
            .max()
            .unwrap_or_else(SystemTime::now);
        let paths = std::iter::once(fp.clone())
            .chain(build)
            .chain(unit_deps)
            .collect();
        units.push(Unit::new(fp, paths, keep_all || newest >= cutoff));
    }
    for (_, pkg) in names(&profile.join("build")) {
        if !is_real_dir(&pkg) {
            continue;
        }
        for (name, h) in names(&pkg) {
            if !is_hex16(&name) || !is_real_dir(&h) {
                continue;
            }
            // Unlistable counts as unknown: kept.
            if fs::read_dir(&h).map_or(true, |rd| {
                rd.into_iter()
                    .any(|e| e.map_or(true, |e| !is_unit_entry(&e.file_name())))
            }) {
                // Kept, a unit with its dependencies too.
                if is_unit_dir(&h) {
                    units.push(Unit::new(h.join("fingerprint"), vec![h.clone()], true));
                }
                rest.unknown.push(h);
                continue;
            }
            // Only what exists is aged: a missing `run` (a lib unit) is not "unreadable".
            let parts = ["out", "run"]
                .map(|n| h.join(n))
                .into_iter()
                .filter(|p| fs::symlink_metadata(p).is_ok());
            if is_unit_dir(&h) {
                let fp = h.join("fingerprint");
                let newest = [newest_use(&h, false), newest_use(&fp, false)]
                    .into_iter()
                    .chain(parts.map(|p| newest_use(&p, true)))
                    .max()
                    .unwrap_or_else(SystemTime::now);
                units.push(Unit::new(fp, vec![h], keep_all || newest >= cutoff));
            } else if !keep_all
                && std::iter::once(newest_use(&h, true))
                    .chain(parts.map(|p| newest_use(&p, true)))
                    .all(|t| t < cutoff)
            {
                // An orphan (an interrupted build or delete): by its own age.
                rest.orphans.push(h);
            }
        }
    }
    rest
}

/// Which final artifacts `cargo-clean` keeps whatever their age: those of the `debug` (dev)
/// and the `release` profile, and those of every other profile (kept outside a git worktree).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeepFinal {
    pub debug: bool,
    pub release: bool,
    /// Every other profile (`false` only inside a git worktree).
    pub others: bool,
}

impl KeepFinal {
    /// Whether the final artifacts of `profile` stay.
    fn keeps(self, profile: &Path) -> bool {
        match profile.file_name().and_then(|n| n.to_str()) {
            Some("debug") => self.debug,
            Some("release") => self.release,
            _ => self.others,
        }
    }
}

/// The regular files at the top of `profile` and of its `examples` (not Cargo's dotfiles,
/// such as its locks) not used since `cutoff`.
fn stale_finals(profile: &Path, cutoff: SystemTime) -> Vec<PathBuf> {
    let examples = profile.join("examples");
    let mut dirs = vec![profile.to_path_buf()];
    if is_real_dir(&examples) {
        dirs.push(examples);
    }
    dirs.iter()
        .flat_map(|d| names(d))
        .filter(|(n, p)| {
            !n.starts_with('.')
                && fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file())
                && newest_use(p, true) < cutoff
        })
        .map(|(_, p)| p)
        .collect()
}

/// The stale entries of the profiles of one target, sorted: the dependency graph spans them
/// all (a cross build uses the build scripts and proc-macros of the host profile). A unit is
/// kept when one of its entries was used since `cutoff`, it is in a profile marked `true`
/// (excluded: everything there stays), or a kept unit was built against it (its fingerprint
/// JSON names it), so a dependency of a crate rebuilt recently stays however old its files are.
/// The final artifacts of a profile (its top-level files and those of `examples`, hard links
/// of `deps` entries) stay unless `keep` allows them to go; those not used since `cutoff` are
/// then listed too.
/// `Err` when a kept unit's dependencies cannot be read: then nothing is listed.
#[cfg(test)]
pub(crate) fn stale_entries(
    profiles: &[(PathBuf, bool)],
    cutoff: SystemTime,
    keep: KeepFinal,
) -> Result<Vec<PathBuf>, String> {
    stale_entries_with_notes(profiles, cutoff, keep).map(|(s, _)| s)
}

/// `stale_entries`, plus the new-layout unit directories kept because they hold an entry
/// Cargo 1.100 does not write (sorted).
pub(crate) fn stale_entries_with_notes(
    profiles: &[(PathBuf, bool)],
    cutoff: SystemTime,
    keep: KeepFinal,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), String> {
    let mut units = Vec::new();
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for (profile, keep_all) in profiles {
        let rest = profile_units(profile, *keep_all, cutoff, &mut units);
        notes.extend(rest.unknown);
        out.extend(rest.orphans);
        // `deps` entries whose unit is gone (an interrupted build or delete): by their own age.
        if !keep_all {
            out.extend(
                rest.deps
                    .into_values()
                    .flatten()
                    .filter(|p| newest_use(p, true) < cutoff),
            );
            for (name, p) in names(&profile.join("incremental")) {
                if name.contains('-') && is_real_dir(&p) && newest_use(&p, true) < cutoff {
                    out.push(p);
                }
            }
            if !keep.keeps(profile) {
                out.extend(stale_finals(profile, cutoff));
            }
        }
    }
    // Every unit storing a fingerprint: twins (none seen on disk) are all kept.
    let mut by_fingerprint: HashMap<u64, Vec<usize>> = HashMap::new();
    for (k, u) in units.iter().enumerate() {
        for f in &u.fingerprints {
            by_fingerprint.entry(*f).or_default().push(k);
        }
    }
    let mut stack: Vec<usize> = (0..units.len()).filter(|&k| units[k].fresh).collect();
    while let Some(k) = stack.pop() {
        let Some(uses) = units[k].uses.clone() else {
            return Err(format!(
                "cannot read the dependencies of {}",
                units[k].fp.display()
            ));
        };
        for f in uses {
            for &d in by_fingerprint.get(&f).into_iter().flatten() {
                if !units[d].fresh {
                    units[d].fresh = true;
                    stack.push(d);
                }
            }
        }
    }
    for u in units.into_iter().filter(|u| !u.fresh) {
        out.extend(u.paths);
    }
    out.sort();
    notes.sort();
    Ok((out, notes))
}

/// A walk entry for `p` (lstat), for the checks of `remove::plan`.
pub(crate) fn matched(p: PathBuf) -> Option<Matched> {
    let m = fs::symlink_metadata(&p).ok()?;
    if m.file_type().is_symlink() {
        return None;
    }
    Some(Matched {
        is_dir: m.is_dir(),
        dev: m.dev(),
        ino: m.ino(),
        path: p,
    })
}

/// One matched target directory: its stale entries, or why it is skipped.
pub(crate) struct Target {
    pub root: PathBuf,
    pub rule: String,
    pub entries: Vec<PathBuf>,
    /// Profiles skipped (a build in progress, no or an unopenable lock, an unreadable
    /// dependency graph), with the reason.
    pub skipped: Vec<(PathBuf, String)>,
    /// New-layout unit directories kept for an entry Cargo 1.100 does not write.
    pub unknown: Vec<PathBuf>,
    /// Locks held until the deletes are done.
    pub locks: Vec<File>,
}

/// The table at `path` (TOML), or `None` when it is missing or not TOML.
fn read_toml(path: &Path) -> Option<toml::Table> {
    let text = fs::read_to_string(path).ok()?;
    text.parse::<toml::Table>().ok()
}

/// `build.<key>` of the nearest Cargo config file at or above `dir`, else of
/// `<home>/.cargo/config.toml`, resolved against the directory holding that `.cargo`. A value
/// with a `{...}` template is not resolved (`None`).
fn config_dir(dir: &Path, home: &Path, key: &str) -> Option<PathBuf> {
    let found = dir.ancestors().chain(std::iter::once(home)).find_map(|d| {
        ["config.toml", "config"].iter().find_map(|n| {
            let v = read_toml(&d.join(".cargo").join(n))?
                .get("build")?
                .get(key)?
                .as_str()?
                .to_owned();
            Some((d.to_path_buf(), v))
        })
    });
    let (base, v) = found?;
    if v.contains('{') {
        return None;
    }
    Some(base.join(crate::config::expand_tilde(&v, home)))
}

/// The workspace root of the package whose manifest is `manifest`: the nearest directory at or
/// above it whose `Cargo.toml` has a `[workspace]` table, else the manifest's own directory.
/// `None` when the manifest is not a Cargo manifest (no `[package]` nor `[workspace]`).
fn workspace_root(manifest: &Path) -> Option<PathBuf> {
    let own = read_toml(manifest)?;
    let dir = manifest.parent()?;
    if own.contains_key("workspace") {
        return Some(dir.to_path_buf());
    }
    if !own.contains_key("package") {
        return None;
    }
    let ws = dir
        .ancestors()
        .skip(1)
        .find(|d| read_toml(&d.join("Cargo.toml")).is_some_and(|t| t.contains_key("workspace")));
    Some(ws.unwrap_or(dir).to_path_buf())
}

/// The target and build directories of the projects whose `Cargo.toml` files were found, each
/// once, with the manifest that named it: `build.target-dir` (default `<workspace>/target`) and
/// `build.build-dir` of the Cargo config. Only directories carrying Cargo's `CACHEDIR.TAG` are
/// kept.
/// The second value lists the existing directories a manifest names that lack the tag (never
/// cleaned, reported so the skip is visible).
pub(crate) fn target_dirs(
    manifests: &[PathBuf],
    home: &Path,
) -> (Vec<(PathBuf, String)>, Vec<PathBuf>) {
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    let mut untagged: Vec<PathBuf> = Vec::new();
    for m in manifests {
        let Some(ws) = workspace_root(m) else {
            continue;
        };
        let target = config_dir(&ws, home, "target-dir").unwrap_or_else(|| ws.join("target"));
        let build = config_dir(&ws, home, "build-dir");
        for d in std::iter::once(target).chain(build) {
            let Ok(real) = fs::canonicalize(&d) else {
                continue;
            };
            if !is_cargo_target(&real) {
                if is_real_dir(&real) && !untagged.contains(&real) {
                    untagged.push(real);
                }
            } else if !out.iter().any(|(p, _)| *p == real) {
                out.push((real, ws.join("Cargo.toml").display().to_string()));
            }
        }
    }
    out.sort();
    untagged.sort();
    (out, untagged)
}

/// How far below a found target `add_tagged_targets` looks for tagged directories (the
/// deepest seen is 6).
const TAG_SCAN_DEPTH: usize = 8;

/// What `Tagger::add` made of a candidate directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tagged {
    Added,
    AlreadyFound,
    /// It lies inside a found target and holds or lies in one of its profiles (a `<triple>`
    /// dir): refused, and so is everything below it.
    OwnsProfile,
    /// It holds a profile of a found target below it (a shared tagged parent): refused alone.
    HoldsTarget,
    NotTarget,
}

/// The state of `add_tagged_targets`: the profiles of the found targets, with their target.
struct Tagger {
    /// `(profile, its target root)`, for the containment checks.
    profiles: Vec<(PathBuf, PathBuf)>,
    /// The same profiles, for pruning the scan.
    profile_set: HashSet<PathBuf>,
    /// Directories refused as `OwnsProfile`.
    refused: Vec<PathBuf>,
}

impl Tagger {
    fn track(&mut self, root: &Path) {
        for p in profile_dirs(root) {
            self.profile_set.insert(p.clone());
            self.profiles.push((p, root.to_path_buf()));
        }
    }

    /// Adds `d` to `found` when it is a tagged Cargo target that is no part of one found.
    fn add(&mut self, found: &mut Vec<(PathBuf, String)>, d: &Path) -> Tagged {
        let Ok(real) = fs::canonicalize(d) else {
            return Tagged::NotTarget;
        };
        if !is_cargo_target(&real) {
            return Tagged::NotTarget;
        }
        if found.iter().any(|(p, _)| *p == real) {
            return Tagged::AlreadyFound;
        }
        if self.refused.iter().any(|r| real.starts_with(r)) {
            return Tagged::OwnsProfile;
        }
        let mut holds = false;
        for (p, root) in &self.profiles {
            if p.starts_with(&real) || real.starts_with(p) {
                if real.starts_with(root) {
                    self.refused.push(real);
                    return Tagged::OwnsProfile;
                }
                holds = true;
            }
        }
        if holds {
            return Tagged::HoldsTarget;
        }
        self.track(&real);
        let rule = real.join("CACHEDIR.TAG").display().to_string();
        found.push((real, rule));
        Tagged::Added
    }

    /// Looks for tagged targets in `dir` and up to `depth_left - 1` levels below it, never
    /// into a profile, a unit directory or the internals of a profile-like directory, `.git`,
    /// `node_modules`, a symlink or another device, nor below an added or refused target.
    /// Only one directory is open at a time.
    fn scan(
        &mut self,
        found: &mut Vec<(PathBuf, String)>,
        dir: &Path,
        dev: u64,
        depth_left: usize,
    ) {
        if depth_left == 0 {
            return;
        }
        // A lock-less profile is no profile, its internals are still not walked.
        let profile_like = is_real_dir(&dir.join(".fingerprint")) || has_new_units(dir);
        for c in child_dirs(dir) {
            let name = c.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if matches!(name, ".git" | "node_modules")
                || (profile_like
                    && matches!(name, "incremental" | "deps" | ".fingerprint" | "build"))
                || self.profile_set.contains(&c)
                || fs::symlink_metadata(&c).map_or(true, |m| m.dev() != dev)
                || is_unit_dir(&c)
            {
                continue;
            }
            let tagged = if is_cargo_target(&c) {
                self.add(found, &c)
            } else {
                Tagged::NotTarget
            };
            if matches!(tagged, Tagged::NotTarget | Tagged::HoldsTarget) {
                self.scan(found, &c, dev, depth_left - 1);
            }
        }
    }
}

/// Adds the Cargo target directories no manifest names (a `CARGO_TARGET_DIR`): the parents of
/// the `CACHEDIR.TAG` files `tags` the walk found, then tagged directories down to
/// `TAG_SCAN_DEPTH` levels below the nearest found target (`target/dev-stand/<name>/...`);
/// a tag deeper than that is not found. Each is named by its own tag file. Only directories
/// with Cargo's tag are added, and never one that holds or lies in a profile of an already
/// found target (Cargo also tags `target/<triple>`, a part of its target), nor anything tagged
/// below such a dir inside a found target.
pub(crate) fn add_tagged_targets(found: &mut Vec<(PathBuf, String)>, tags: &[PathBuf]) {
    let mut tagger = Tagger {
        profiles: Vec::new(),
        profile_set: HashSet::new(),
        refused: Vec::new(),
    };
    for (r, _) in found.iter() {
        tagger.track(r);
    }
    // Ancestors first: an outer tagged dir is never dropped for holding a nested one's profile.
    let mut dirs: Vec<&Path> = tags.iter().filter_map(|t| t.parent()).collect();
    dirs.sort_by_key(|d| d.components().count());
    for d in dirs {
        tagger.add(found, d);
    }
    let mut i = 0;
    while i < found.len() {
        let root = found[i].0.clone();
        if let Ok(m) = fs::symlink_metadata(&root) {
            tagger.scan(found, &root, m.dev(), TAG_SCAN_DEPTH);
        }
        i += 1;
    }
    found.sort();
}

/// Whether `dir` lies in a linked git worktree: the nearest `.git` at or above it is a file
/// whose `gitdir:` names a directory inside a `worktrees` directory that holds `commondir`.
pub(crate) fn in_worktree(dir: &Path) -> bool {
    let Some(git) = dir
        .ancestors()
        .map(|a| a.join(".git"))
        .find(|g| fs::symlink_metadata(g).is_ok())
    else {
        return false;
    };
    if !fs::symlink_metadata(&git).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut text = String::new();
    if File::open(&git)
        .and_then(|f| f.take(4096).read_to_string(&mut text))
        .is_err()
    {
        return false;
    }
    text.lines()
        .next()
        .and_then(|l| l.strip_prefix("gitdir:"))
        .is_some_and(|p| {
            // Only a linked worktree's gitdir holds `commondir` (a submodule's does not).
            let g = git.parent().unwrap_or(dir).join(p.trim());
            g.join("commondir").is_file()
                && g.parent()
                    .is_some_and(|d| d.file_name().is_some_and(|n| n == "worktrees"))
        })
}

/// Whether an exclude matches `p` or a directory between `root` (not included) and `p`.
fn excluded_below(p: &Path, root: &Path, matcher: &Matcher) -> bool {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c == root || !c.starts_with(root) {
            return false;
        }
        if matcher.excludes(c, c != p || is_real_dir(c)) {
            return true;
        }
        cur = c.parent();
    }
    false
}

/// Whether an exclude keeps the whole target at `root` (as `collect` checks it): the root, its
/// realpath or one of their ancestors.
pub(crate) fn root_excluded(root: &Path, matcher: &Matcher) -> bool {
    excluded_at_or_above(root, matcher)
        || fs::canonicalize(root).is_ok_and(|r| excluded_at_or_above(&r, matcher))
}

/// Whether an exclude matches `p` or one of its ancestors.
fn excluded_at_or_above(p: &Path, matcher: &Matcher) -> bool {
    p.ancestors()
        .take_while(|a| a.parent().is_some())
        .any(|a| matcher.excludes(a, true))
}

/// Collects the stale entries (not used for `max_age_secs`) of every target directory; entries
/// an exclude matches are left out.
pub(crate) fn collect(
    targets: Vec<(PathBuf, String)>,
    matcher: &Matcher,
    max_age_secs: u64,
    keep: KeepFinal,
) -> Vec<Target> {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(max_age_secs))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut out = Vec::new();
    for (root, rule) in targets {
        let mut t = Target {
            root,
            rule,
            entries: Vec::new(),
            skipped: Vec::new(),
            unknown: Vec::new(),
            locks: Vec::new(),
        };
        let Ok(real_root) = fs::canonicalize(&t.root) else {
            continue;
        };
        // Every profile is locked first: the graph spans them, so one busy profile skips the
        // whole target.
        if excluded_at_or_above(&t.root, matcher) || excluded_at_or_above(&real_root, matcher) {
            continue;
        }
        let (profiles, lockless): (Vec<PathBuf>, Vec<PathBuf>) = profile_candidates(&t.root)
            .into_iter()
            .partition(|p| is_profile(p));
        // New-layout units without a lock file: skipped like a legacy profile without one.
        for p in lockless {
            t.skipped.push((p, "no Cargo lock file".into()));
        }
        let profiles: Vec<(PathBuf, bool)> = profiles
            .into_iter()
            .map(|p| {
                let ex = excluded_below(&p, &t.root, matcher);
                (p, ex)
            })
            .collect();
        for (profile, _) in &profiles {
            match lock_profile(profile) {
                Ok(lock) => t.locks.extend(lock),
                Err(why) => t.skipped.push((profile.clone(), why)),
            }
        }
        if !t.skipped.is_empty() {
            t.locks.clear();
            out.push(t);
            continue;
        }
        // A worktree's builds are throwaway: every profile's stale final artifacts go too.
        let keep = if in_worktree(&t.root) {
            KeepFinal {
                debug: false,
                release: false,
                others: false,
            }
        } else {
            keep
        };
        match stale_entries_with_notes(&profiles, cutoff, keep) {
            Err(why) => t.skipped.push((t.root.clone(), why)),
            Ok((entries, unknown)) => {
                t.unknown = unknown;
                // realpath per parent directory: thousands of entries share one.
                let mut inside: HashMap<PathBuf, bool> = HashMap::new();
                t.entries.extend(entries.into_iter().filter(|p| {
                    // An excluded entry or ancestor stays, and nothing outside the target goes
                    // (backstop: symlinked directories are never entered).
                    !excluded_below(p, &t.root, matcher)
                        && p.parent().is_some_and(|d| {
                            *inside.entry(d.to_path_buf()).or_insert_with(|| {
                                fs::canonicalize(d).is_ok_and(|d| d.starts_with(&real_root))
                            })
                        })
                }));
            }
        }
        out.push(t);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;

    const KEEP: KeepFinal = KeepFinal {
        debug: true,
        release: true,
        others: true,
    };

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn tmp(tag: &str) -> Tmp {
        let d = std::env::temp_dir().join(format!(
            "acz-cargo-clean-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::remove_dir_all(&d).ok();
        fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    fn old(p: &Path) {
        let t = SystemTime::now() - Duration::from_secs(100 * 86_400);
        let times = FileTimes::new().set_accessed(t).set_modified(t);
        // Directories are opened read-only; set_times works on them too.
        File::open(p).unwrap().set_times(times).unwrap();
    }

    fn file(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    }

    /// A target with one old unit `a` and one fresh unit `b` in `debug`.
    fn target(root: &Path) -> PathBuf {
        let t = root.join("target");
        fs::create_dir_all(&t).unwrap();
        fs::write(
            t.join("CACHEDIR.TAG"),
            format!(
                "{CACHEDIR_SIGNATURE}\n# This file is a cache directory tag created by cargo.\n"
            ),
        )
        .unwrap();
        let p = t.join("debug");
        let ha = "0123456789abcdef";
        let hb = "fedcba9876543210";
        for f in [
            format!(".fingerprint/a-{ha}/lib-a"),
            format!("deps/liba-{ha}.rlib"),
            format!("deps/a-{ha}.d"),
            format!("build/a-{ha}/out"),
            "incremental/a-0abc/s-1/x".into(),
            format!(".fingerprint/b-{hb}/lib-b"),
            format!("deps/libb-{hb}.rlib"),
            "incremental/b-0def/s-1/x".into(),
            "app".into(),
            ".cargo-lock".into(),
        ] {
            file(&p.join(f));
        }
        for f in [
            format!(".fingerprint/a-{ha}/lib-a"),
            format!(".fingerprint/a-{ha}"),
            format!("deps/liba-{ha}.rlib"),
            format!("deps/a-{ha}.d"),
            format!("build/a-{ha}/out"),
            format!("build/a-{ha}"),
            "incremental/a-0abc/s-1".into(),
            "incremental/a-0abc".into(),
            "app".into(),
        ] {
            old(&p.join(f));
        }
        t
    }

    #[test]
    fn final_artifacts_go_only_when_allowed() {
        let d = tmp("finals");
        let t = target(&d.0);
        let p = t.join("debug");
        for n in ["app", "app.d", "examples/demo", "new", "examples/.x"] {
            file(&p.join(n));
        }
        for n in ["app", "app.d", "examples/demo", "examples/.x"] {
            old(&p.join(n));
        }
        old(&p.join(".cargo-lock"));
        let finals = |keep| {
            stale_entries(&[(p.clone(), false)], cutoff(), keep)
                .unwrap()
                .into_iter()
                .filter_map(|e| e.strip_prefix(&p).ok().map(|r| r.display().to_string()))
                .filter(|r| {
                    !r.starts_with("deps")
                        && !r.starts_with(".fingerprint")
                        && !r.starts_with("build")
                        && !r.starts_with("incremental")
                })
                .collect::<Vec<_>>()
        };
        assert!(finals(KEEP).is_empty());
        let rel = KeepFinal {
            debug: true,
            release: false,
            others: true,
        };
        assert!(finals(rel).is_empty());
        let dbg = KeepFinal {
            debug: false,
            release: true,
            others: true,
        };
        assert_eq!(finals(dbg), ["app", "app.d", "examples/demo"]);
    }

    #[test]
    fn hashes() {
        assert_eq!(
            unit_hash("blake3-4705c8f789ee46af"),
            Some("4705c8f789ee46af")
        );
        assert_eq!(unit_hash("foo-bar"), None);
        assert_eq!(
            deps_hash("blake3-4705c8f789ee46af.blake3.81d4-cgu.0.rcgu.o"),
            Some("4705c8f789ee46af")
        );
        assert_eq!(deps_hash("app-4705c8f789ee46af"), Some("4705c8f789ee46af"));
        assert_eq!(deps_hash("app-4705c8f789ee46afx"), None);
        assert_eq!(deps_hash("app.d"), None);
    }

    #[test]
    fn only_old_units_are_stale() {
        let d = tmp("stale");
        let t = target(&d.0);
        assert!(is_cargo_target(&t));
        assert!(!is_cargo_target(&d.0));
        let p = t.join("debug");
        assert_eq!(profile_dirs(&t), vec![p.clone()]);
        let cutoff = SystemTime::now() - Duration::from_secs(30 * 86_400);
        let got: Vec<String> = stale_entries(&[(p.clone(), false)], cutoff, KEEP)
            .unwrap()
            .iter()
            .map(|x| x.strip_prefix(&p).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            got,
            vec![
                ".fingerprint/a-0123456789abcdef",
                "build/a-0123456789abcdef",
                "deps/a-0123456789abcdef.d",
                "deps/liba-0123456789abcdef.rlib",
                "incremental/a-0abc",
            ]
        );
    }

    #[test]
    fn a_fresh_deps_file_keeps_its_unit() {
        let d = tmp("fresh");
        let t = target(&d.0);
        let p = t.join("debug");
        // Used now: the whole unit `a` stays.
        file(&p.join("deps/liba-0123456789abcdef.rmeta"));
        let cutoff = SystemTime::now() - Duration::from_secs(30 * 86_400);
        let got = stale_entries(&[(p, false)], cutoff, KEEP).unwrap();
        assert!(
            !got.iter()
                .any(|x| x.to_string_lossy().contains("0123456789abcdef"))
        );
        assert!(got.iter().any(|x| x.ends_with("incremental/a-0abc")));
    }

    #[test]
    fn a_held_lock_skips_the_profile() {
        let d = tmp("lock");
        let t = target(&d.0);
        let held = File::open(t.join("debug/.cargo-lock")).unwrap();
        held.lock().unwrap();
        let m = Matcher::new(&[format!("{}/target", d.0.display())], &[], None).unwrap();
        let got = collect(vec![(t.clone(), "r".into())], &m, 30 * 86_400, KEEP);
        assert_eq!(got.len(), 1);
        assert!(got[0].entries.is_empty());
        assert_eq!(got[0].skipped.len(), 1);
        drop(held);
        // A child another test forks (ditto) shares the descriptor until its exec: retry.
        let mut got = collect(vec![(t.clone(), "r".into())], &m, 30 * 86_400, KEEP);
        for _ in 0..100 {
            if got[0].skipped.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            got = collect(vec![(t.clone(), "r".into())], &m, 30 * 86_400, KEEP);
        }
        assert_eq!(got[0].entries.len(), 5, "{:?}", got[0].skipped);
        assert_eq!(got[0].locks.len(), 1);
    }

    #[test]
    fn excludes() {
        let d = tmp("exc");
        let t = target(&d.0);
        let m = Matcher::new(&[], &["a-0abc".to_owned()], None).unwrap();
        let got = collect(vec![(t, "r".into())], &m, 30 * 86_400, KEEP);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].entries.len(), 4);
    }

    #[test]
    fn target_dirs_follow_workspace_and_cargo_config() {
        let d = tmp("ws");
        let home = d.0.join("home");
        fs::create_dir_all(&home).unwrap();
        // Workspace `ws` with a member: one target, named by the workspace manifest.
        let ws = d.0.join("ws");
        file(&ws.join("crates/m/src/lib.rs"));
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/m\"]\n",
        )
        .unwrap();
        fs::write(ws.join("crates/m/Cargo.toml"), "[package]\nname = \"m\"\n").unwrap();
        target(&ws);
        // Package `p` whose .cargo/config.toml moves the target dir to `out`.
        let p = d.0.join("p");
        file(&p.join(".cargo/config.toml"));
        fs::write(
            p.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"out\"\n",
        )
        .unwrap();
        fs::write(p.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
        let out = target(&p);
        fs::rename(&out, p.join("out")).unwrap();
        // A `target` without the tag and a file that is not a manifest are ignored.
        let q = d.0.join("q");
        fs::create_dir_all(q.join("target")).unwrap();
        fs::write(q.join("Cargo.toml"), "[package]\nname = \"q\"\n").unwrap();
        file(&d.0.join("z/Cargo.toml"));
        let (got, untagged) = target_dirs(
            &[
                ws.join("crates/m/Cargo.toml"),
                ws.join("Cargo.toml"),
                p.join("Cargo.toml"),
                q.join("Cargo.toml"),
                d.0.join("z/Cargo.toml"),
            ],
            &home,
        );
        let real = |x: PathBuf| fs::canonicalize(x).unwrap();
        assert_eq!(
            got,
            vec![
                (
                    real(p.join("out")),
                    p.join("Cargo.toml").display().to_string()
                ),
                (
                    real(ws.join("target")),
                    ws.join("Cargo.toml").display().to_string()
                ),
            ]
        );
        assert_eq!(untagged, vec![real(q.join("target"))]);
    }

    const CUTOFF: u64 = 30 * 86_400;

    fn cutoff() -> SystemTime {
        SystemTime::now() - Duration::from_secs(CUTOFF)
    }

    #[test]
    fn json_deps_parse() {
        let j = r#"{"rustc":1,"features":"[\"a]\"]","deps":[[30,"globset",false,1469],[31,"x,y",true,7]],"local":[]}"#;
        assert_eq!(json_deps(j), Some(vec![1469, 7]));
        assert_eq!(json_deps(r#"{"deps":[]}"#), Some(vec![]));
        assert_eq!(json_deps(r#"{"deps":[[1,"a",false,"x"]]}"#), None);
        assert_eq!(json_deps(r#"{"x":1}"#), None);
    }

    #[test]
    #[expect(clippy::format_collect, reason = "test fixture: a hex fingerprint")]
    fn a_dependency_of_a_fresh_unit_stays() {
        let d = tmp("graph");
        let t = target(&d.0);
        let p = t.join("debug");
        let n: u64 = 0x1122_3344_5566_7788;
        let le: String = n.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let fa = p.join(".fingerprint/a-0123456789abcdef");
        fs::write(fa.join("lib-a"), le).unwrap();
        old(&fa.join("lib-a"));
        old(&fa);
        fs::write(
            p.join(".fingerprint/b-fedcba9876543210/lib-b.json"),
            format!(r#"{{"deps":[[1,"a",false,{n}]]}}"#),
        )
        .unwrap();
        let got = stale_entries(&[(p.clone(), false)], cutoff(), KEEP).unwrap();
        assert!(
            !got.iter()
                .any(|x| x.to_string_lossy().contains("0123456789abcdef")),
            "{got:?}"
        );
        // An unparseable JSON of a fresh unit: nothing of the profile is listed.
        fs::write(p.join(".fingerprint/b-fedcba9876543210/lib-b.json"), "{").unwrap();
        assert!(stale_entries(&[(p, false)], cutoff(), KEEP).is_err());
    }

    #[test]
    fn symlinked_subdirs_are_not_entered() {
        let d = tmp("link");
        let t = target(&d.0);
        let p = t.join("debug");
        let outside = d.0.join("outside");
        file(&outside.join("x-1/f"));
        file(&outside.join("liba-0123456789abcdef.rlib"));
        for f in ["x-1/f", "x-1", "liba-0123456789abcdef.rlib"] {
            old(&outside.join(f));
        }
        fs::remove_dir_all(p.join("incremental")).unwrap();
        std::os::unix::fs::symlink(&outside, p.join("incremental")).unwrap();
        fs::remove_dir_all(p.join("deps")).unwrap();
        std::os::unix::fs::symlink(&outside, p.join("deps")).unwrap();
        let got = stale_entries(&[(p.clone(), false)], cutoff(), KEEP).unwrap();
        assert!(
            got.iter()
                .all(|x| !x.starts_with(p.join("incremental")) && !x.starts_with(p.join("deps"))),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|x| x.ends_with(".fingerprint/a-0123456789abcdef"))
        );
    }

    #[test]
    fn an_excluded_profile_stays() {
        let d = tmp("exprof");
        let t = target(&d.0);
        let m = Matcher::new(&[], &["debug".to_owned()], None).unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].entries.is_empty() && got[0].skipped.is_empty());
    }

    #[test]
    fn every_lock_file_counts() {
        let d = tmp("locks");
        let t = target(&d.0);
        let p = t.join("debug");
        fs::write(p.join(".cargo-build-lock"), "").unwrap();
        let held = File::open(p.join(".cargo-build-lock")).unwrap();
        held.lock().unwrap();
        assert!(lock_profile(&p).unwrap_err().contains(".cargo-build-lock"));
        drop(held);
        // Probably a child forked by a concurrent test: it shares the open file (and so the flock) until
        // its exec closes it, so the release may be seen a moment late.
        let mut got = lock_profile(&p);
        for _ in 0..100 {
            if got.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            got = lock_profile(&p);
        }
        assert_eq!(got.unwrap().len(), 2);
        fs::remove_file(p.join(".cargo-lock")).unwrap();
        fs::remove_file(p.join(".cargo-build-lock")).unwrap();
        assert_eq!(lock_profile(&p).unwrap_err(), "no Cargo lock file");
    }

    #[test]
    #[expect(
        clippy::format_collect,
        clippy::many_single_char_names,
        reason = "test fixture: a hex fingerprint and short path names"
    )]
    fn the_graph_spans_the_profiles_of_a_target() {
        let d = tmp("cross");
        let t = target(&d.0);
        let n: u64 = 42;
        let le: String = n.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let fa = t.join("debug/.fingerprint/a-0123456789abcdef");
        fs::write(fa.join("lib-a"), le).unwrap();
        old(&fa.join("lib-a"));
        old(&fa);
        // A fresh unit of a cross profile built against the host unit `a`.
        let x = t.join("aarch64-apple-darwin/debug");
        let fx = x.join(".fingerprint/app-1111111111111111");
        file(&fx.join("bin-app.json"));
        fs::write(
            fx.join("bin-app.json"),
            format!(r#"{{"deps":[[1,"a",false,{n}]]}}"#),
        )
        .unwrap();
        file(&x.join(".cargo-lock"));
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(vec![(t.clone(), "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].skipped.is_empty(), "{:?}", got[0].skipped);
        assert!(
            !got[0]
                .entries
                .iter()
                .any(|p| p.to_string_lossy().contains("0123456789abcdef"))
        );
        assert!(
            got[0]
                .entries
                .iter()
                .any(|p| p.ends_with("incremental/a-0abc"))
        );
        // One busy profile skips the whole target.
        drop(got);
        let held = File::open(x.join(".cargo-lock")).unwrap();
        held.lock().unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].entries.is_empty() && got[0].locks.is_empty());
    }

    #[test]
    fn untagged_targets_are_reported() {
        let d = tmp("untagged");
        let q = d.0.join("q");
        fs::create_dir_all(q.join("target")).unwrap();
        fs::write(q.join("Cargo.toml"), "[package]\nname = \"q\"\n").unwrap();
        let (got, untagged) = target_dirs(&[q.join("Cargo.toml")], &d.0);
        assert!(got.is_empty());
        assert_eq!(untagged, vec![fs::canonicalize(q.join("target")).unwrap()]);
    }

    #[test]
    fn tagged_dirs_below_a_target_and_from_the_walk_are_added() {
        let d = tmp("tagged");
        let outer = target(&d.0);
        // `target/dev-stand/cargo` (two levels): a tagged target; `target/n` holds a profile, so
        // it is part of the outer target (like a `<triple>` dir).
        let nested = target(&outer.join("dev-stand"));
        fs::rename(&nested, outer.join("dev-stand/cargo")).unwrap();
        let one = target(&outer.join("tmp"));
        fs::rename(&one, outer.join("n")).unwrap();
        fs::remove_dir_all(outer.join("tmp")).unwrap();
        // A dir with a foreign tag is not Cargo's.
        file(&outer.join("other/CACHEDIR.TAG"));
        // A tag the walk found elsewhere (`.var/x`).
        let var = target(&d.0.join(".var"));
        fs::rename(&var, d.0.join(".var/x")).unwrap();
        let real = |x: PathBuf| fs::canonicalize(x).unwrap();
        let mut found = vec![(real(outer.clone()), "m".to_owned())];
        add_tagged_targets(&mut found, &[d.0.join(".var/x/CACHEDIR.TAG")]);
        let roots: Vec<PathBuf> = found.iter().map(|(p, _)| p.clone()).collect();
        let mut want = vec![
            real(d.0.join(".var/x")),
            real(outer.clone()),
            real(outer.join("dev-stand/cargo")),
        ];
        want.sort();
        assert_eq!(roots, want);
        // Profiles of the outer target are never taken as nested targets.
        assert!(!roots.contains(&real(outer.join("debug"))));
    }

    #[test]
    fn worktree_detection() {
        let d = tmp("wt");
        let main = d.0.join("main");
        fs::create_dir_all(main.join(".git/worktrees/w")).unwrap();
        fs::write(main.join(".git/worktrees/w/commondir"), "../..\n").unwrap();
        let wt = d.0.join("w");
        fs::create_dir_all(wt.join("sub")).unwrap();
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/w").display()),
        )
        .unwrap();
        assert!(in_worktree(&wt.join("sub")));
        assert!(!in_worktree(&main));
        // A submodule's `.git` file points into `modules`, not `worktrees`.
        let sm = d.0.join("sm");
        fs::create_dir_all(&sm).unwrap();
        fs::write(sm.join(".git"), "gitdir: ../main/.git/modules/sm\n").unwrap();
        assert!(!in_worktree(&sm));
    }

    #[test]
    fn a_worktree_target_loses_stale_finals_of_every_profile() {
        let d = tmp("wtfinal");
        let main = d.0.join("main");
        fs::create_dir_all(main.join(".git/worktrees/w")).unwrap();
        fs::write(main.join(".git/worktrees/w/commondir"), "../..\n").unwrap();
        let wt = d.0.join("w");
        fs::create_dir_all(&wt).unwrap();
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/w").display()),
        )
        .unwrap();
        let t = target(&wt);
        for prof in ["release", "dist"] {
            let p = t.join(prof);
            file(&p.join(".fingerprint/x-00000000000000aa/f"));
            file(&p.join(".cargo-lock"));
            file(&p.join("bin"));
            old(&p.join("bin"));
        }
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(vec![(t.clone(), "r".into())], &m, CUTOFF, KEEP);
        for prof in ["debug", "release", "dist"] {
            let fin = if prof == "debug" { "app" } else { "bin" };
            assert!(
                got[0]
                    .entries
                    .contains(&fs::canonicalize(&t).unwrap().join(prof).join(fin))
                    || got[0].entries.contains(&t.join(prof).join(fin)),
                "{prof}: {:?}",
                got[0].entries
            );
        }
        // Outside a worktree the same finals stay.
        fs::remove_file(wt.join(".git")).unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert!(
            !got[0]
                .entries
                .iter()
                .any(|e| e.ends_with("bin") || e.ends_with("app"))
        );
    }

    #[test]
    fn a_tagged_triple_dir_is_not_a_second_target() {
        let d = tmp("triple");
        let t = target(&d.0);
        // Cargo tags `target/<triple>`; its profiles belong to the outer target.
        let tr = target(&d.0.join("x"));
        fs::rename(&tr, t.join("aarch64-apple-darwin")).unwrap();
        // A tag the walk found inside the outer target's profile is not a target either.
        let inner = target(&d.0.join("y"));
        fs::create_dir_all(t.join("debug/build/z-0123456789abcdef")).unwrap();
        fs::rename(&inner, t.join("debug/build/z-0123456789abcdef/out")).unwrap();
        let real = fs::canonicalize(&t).unwrap();
        let mut found = vec![(real.clone(), "m".to_owned())];
        add_tagged_targets(
            &mut found,
            &[t.join("debug/build/z-0123456789abcdef/out/CACHEDIR.TAG")],
        );
        assert_eq!(found, vec![(real, "m".to_owned())]);
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(found, &m, CUTOFF, KEEP);
        assert!(got.iter().all(|t| t.skipped.is_empty()));
    }

    #[test]
    fn a_submodule_named_worktrees_is_not_a_worktree() {
        let d = tmp("smwt");
        let sm = d.0.join("worktrees/x");
        fs::create_dir_all(d.0.join(".git/modules/worktrees/x")).unwrap();
        fs::create_dir_all(&sm).unwrap();
        fs::write(sm.join(".git"), "gitdir: ../../.git/modules/worktrees/x\n").unwrap();
        assert!(!in_worktree(&sm));
    }

    const HA: &str = "1111111111111111";
    const HB: &str = "2222222222222222";
    const HC: &str = "3333333333333333";

    /// Writes Cargo's tag into `t` (created).
    fn tag(t: &Path) {
        fs::create_dir_all(t).unwrap();
        fs::write(
            t.join("CACHEDIR.TAG"),
            format!(
                "{CACHEDIR_SIGNATURE}\n# This file is a cache directory tag created by cargo.\n"
            ),
        )
        .unwrap();
    }

    /// Ages `p` and, for a real directory, everything below it (never through a symlink).
    fn old_all(p: &Path) {
        let m = fs::symlink_metadata(p).unwrap();
        if m.file_type().is_symlink() {
            return;
        }
        if m.is_dir() {
            for e in fs::read_dir(p).unwrap() {
                old_all(&e.unwrap().path());
            }
        }
        old(p);
    }

    /// A fingerprint as Cargo stores it in a unit's fingerprint file.
    #[expect(clippy::format_collect, reason = "test fixture: a hex fingerprint")]
    fn le_hex(n: u64) -> String {
        n.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A tagged `target` whose `debug` profile holds only its lock so far (no `.fingerprint`).
    fn new_target(root: &Path) -> PathBuf {
        let t = root.join("target");
        tag(&t);
        file(&t.join("debug/.cargo-lock"));
        t
    }

    /// A new-layout unit `build/<pkg>/<hash>` of profile `p`: fingerprint `fp`, built against
    /// `uses`, one `out` file; all of it aged when `stale`.
    fn new_unit(p: &Path, pkg: &str, hash: &str, fp: u64, uses: &[u64], stale: bool) -> PathBuf {
        let u = p.join("build").join(pkg).join(hash);
        let f = u.join("fingerprint");
        fs::create_dir_all(&f).unwrap();
        fs::write(f.join(format!("lib-{pkg}")), le_hex(fp)).unwrap();
        let deps: Vec<String> = uses
            .iter()
            .map(|n| format!(r#"[1,"d",false,{n}]"#))
            .collect();
        fs::write(
            f.join(format!("lib-{pkg}.json")),
            format!(r#"{{"deps":[{}]}}"#, deps.join(",")),
        )
        .unwrap();
        file(&u.join(format!("out/lib{pkg}-{hash}.rlib")));
        if stale {
            old_all(&u);
        }
        u
    }

    /// `got` relative to `base`.
    fn rel(got: &[PathBuf], base: &Path) -> Vec<String> {
        got.iter()
            .map(|x| x.strip_prefix(base).unwrap().display().to_string())
            .collect()
    }

    fn stale_rel(p: &Path) -> Vec<String> {
        rel(
            &stale_entries(&[(p.to_path_buf(), false)], cutoff(), KEEP).unwrap(),
            p,
        )
    }

    #[test]
    fn a_new_layout_profile_is_found() {
        let d = tmp("newprof");
        let t = new_target(&d.0);
        new_unit(&t.join("debug"), "a", HA, 1, &[], false);
        assert_eq!(profile_dirs(&t), vec![t.join("debug")]);
    }

    #[test]
    fn a_new_layout_dir_without_lock_is_not_a_profile() {
        let d = tmp("nolock");
        let t = new_target(&d.0);
        new_unit(&t.join("debug"), "a", HA, 1, &[], false);
        fs::remove_file(t.join("debug/.cargo-lock")).unwrap();
        assert!(profile_dirs(&t).is_empty());
        // A lock without a unit is not one either.
        file(&t.join("debug/.cargo-lock"));
        fs::remove_dir_all(t.join("debug/build/a")).unwrap();
        assert!(profile_dirs(&t).is_empty());
    }

    #[test]
    fn a_tagged_triple_with_a_new_layout_profile_is_not_a_second_target() {
        let d = tmp("newtriple");
        let t = new_target(&d.0);
        new_unit(&t.join("debug"), "a", HA, 1, &[], false);
        let tr = t.join("x86_64-unknown-linux-musl");
        tag(&tr);
        file(&tr.join("debug/.cargo-lock"));
        file(&tr.join("debug/.cargo-build-lock"));
        new_unit(&tr.join("debug"), "b", HB, 2, &[], false);
        let real = fs::canonicalize(&t).unwrap();
        let mut found = vec![(real.clone(), "m".to_owned())];
        add_tagged_targets(&mut found, &[]);
        assert_eq!(found, vec![(real.clone(), "m".to_owned())]);
        assert_eq!(
            profile_dirs(&real),
            vec![
                real.join("debug"),
                real.join("x86_64-unknown-linux-musl/debug")
            ]
        );
    }

    #[test]
    fn a_stale_new_layout_unit_goes_whole() {
        let d = tmp("newstale");
        let p = new_target(&d.0).join("debug");
        new_unit(&p, "a", HA, 1, &[], true);
        new_unit(&p, "b", HB, 2, &[], false);
        assert_eq!(stale_rel(&p), [format!("build/a/{HA}")]);
    }

    #[test]
    fn a_dependency_of_a_fresh_new_layout_unit_stays() {
        let d = tmp("newdep");
        let p = new_target(&d.0).join("debug");
        new_unit(&p, "a", HA, 1, &[], true);
        new_unit(&p, "b", HB, 2, &[1], false);
        new_unit(&p, "c", HC, 3, &[], true);
        assert_eq!(stale_rel(&p), [format!("build/c/{HC}")]);
    }

    #[test]
    fn the_graph_spans_both_layouts() {
        let d = tmp("bothlayouts");
        let p = target(&d.0).join("debug");
        // A fresh new-layout unit built against the stale legacy unit `a`.
        let fa = p.join(".fingerprint/a-0123456789abcdef");
        fs::write(fa.join("lib-a"), le_hex(7)).unwrap();
        old(&fa.join("lib-a"));
        old(&fa);
        new_unit(&p, "n", HA, 8, &[7], false);
        // The fresh legacy unit `b` built against a stale new-layout unit.
        new_unit(&p, "m", HB, 9, &[], true);
        fs::write(
            p.join(".fingerprint/b-fedcba9876543210/lib-b.json"),
            r#"{"deps":[[1,"m",false,9]]}"#,
        )
        .unwrap();
        assert_eq!(stale_rel(&p), ["incremental/a-0abc"]);
    }

    #[test]
    fn an_unreadable_new_layout_json_deletes_nothing() {
        let d = tmp("newjson");
        let p = new_target(&d.0).join("debug");
        let u = new_unit(&p, "a", HA, 1, &[], false);
        fs::write(u.join("fingerprint/lib-a.json"), "{").unwrap();
        new_unit(&p, "b", HB, 2, &[], true);
        assert!(stale_entries(&[(p, false)], cutoff(), KEEP).is_err());
    }

    #[test]
    fn a_held_lock_skips_a_new_layout_target() {
        let d = tmp("newlock");
        let t = new_target(&d.0);
        new_unit(&t.join("debug"), "a", HA, 1, &[], true);
        let held = File::open(t.join("debug/.cargo-lock")).unwrap();
        held.lock().unwrap();
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].entries.is_empty());
        assert_eq!(got[0].skipped.len(), 1, "{:?}", got[0].skipped);
    }

    #[test]
    fn a_hash_named_package_dir_is_not_a_legacy_build_dir() {
        let d = tmp("hashpkg");
        let p = target(&d.0).join("debug");
        // A package build dir named like the legacy `build/a-<hash>` of the stale unit `a`.
        new_unit(&p, "a-0123456789abcdef", HA, 1, &[], false);
        let got = stale_rel(&p);
        assert!(got.contains(&".fingerprint/a-0123456789abcdef".to_owned()));
        assert!(!got.iter().any(|x| x.starts_with("build/")), "{got:?}");
    }

    #[test]
    fn an_orphan_hash_dir_ages_by_itself() {
        let d = tmp("orphan");
        let p = new_target(&d.0).join("debug");
        new_unit(&p, "b", HB, 2, &[], false);
        let o = p.join(format!("build/a/{HA}"));
        file(&o.join("out/x"));
        old_all(&o);
        assert_eq!(stale_rel(&p), [format!("build/a/{HA}")]);
        // Nothing goes from a profile an exclude keeps.
        assert!(
            stale_entries(&[(p, true)], cutoff(), KEEP)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_orphan_is_aged_by_its_own_mtime() {
        let d = tmp("orphanfresh");
        let p = new_target(&d.0).join("debug");
        new_unit(&p, "b", HB, 2, &[], false);
        // A fresh `out` keeps the orphan however old the hash dir is.
        let o = p.join(format!("build/a/{HA}"));
        file(&o.join("out/x"));
        old(&o);
        let c = p.join(format!("build/c/{HC}"));
        file(&c.join("out/x"));
        old_all(&c);
        assert_eq!(stale_rel(&p), [format!("build/c/{HC}")]);
    }

    /// Fingerprint files of a real `serde` build (cargo 1.100): its lib, the run of its build
    /// script and the build script's compile, as `build/serde/<hash>/fingerprint` holds them.
    const SERDE_LIB: &str = "4e431ff51f498a95";
    const SERDE_LIB_JSON: &str = r#"{"rustc":4106920547260086991,"features":"[\"default\", \"derive\", \"serde_derive\", \"std\"]","declared_features":"[\"alloc\", \"default\", \"derive\", \"rc\", \"serde_derive\", \"std\", \"unstable\"]","target":11327258112168116673,"profile":9469513639638652478,"path":9419856177450683466,"deps":[[6557439603276904804,"build_script_build",false,8493279237032929303],[11029742160753049355,"serde_core",false,9158963628958607518],[13312204359551525516,"serde_derive",false,9510928690626660222]],"local":[{"CheckDepInfo":{"dep_info":"debug/build/serde/19b3303b94c0caeb/fingerprint/dep-lib-serde","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;
    const SERDE_RUN: &str = "17688c7d7730de75";
    const SERDE_RUN_JSON: &str = r#"{"rustc":4106920547260086991,"features":"","declared_features":"","target":0,"profile":0,"path":0,"deps":[[6557439603276904804,"build_script_build",false,6937166702504367814]],"local":[{"RerunIfChanged":{"output":"debug/build/serde/623dc7e233f8ee5d/run/stdout","paths":["build.rs"]}}],"rustflags":[],"config":0,"compile_kind":0}"#;
    const SERDE_BUILD: &str = "c6d6707a5cc44560";
    const SERDE_BUILD_JSON: &str = r#"{"rustc":4106920547260086991,"features":"[\"default\", \"derive\", \"serde_derive\", \"std\"]","declared_features":"[\"alloc\", \"default\", \"derive\", \"rc\", \"serde_derive\", \"std\", \"unstable\"]","target":5408242616063297496,"profile":7750172969620843481,"path":4917734833953488092,"deps":[],"local":[{"CheckDepInfo":{"dep_info":"debug/build/serde/d229b296255535df/fingerprint/dep-build-script-build-script-build","fingerprint":"mtime"}}],"rustflags":[],"config":9396254390672932401,"compile_kind":0}"#;

    #[test]
    fn a_real_serde_fingerprint_trio_is_kept_by_its_lib() {
        assert_eq!(
            json_deps(SERDE_LIB_JSON),
            Some(vec![
                8_493_279_237_032_929_303,
                9_158_963_628_958_607_518,
                9_510_928_690_626_660_222
            ])
        );
        let d = tmp("serde");
        let p = new_target(&d.0).join("debug");
        let serde = p.join("build/serde");
        let build = "build-script-build-script-build";
        let run = format!("run-{build}");
        let unit = |h: &str, files: [(&str, &str); 2], dirs: &[&str]| {
            let u = serde.join(h);
            for (n, text) in files {
                file(&u.join("fingerprint").join(n));
                fs::write(u.join("fingerprint").join(n), text).unwrap();
            }
            for dir in dirs {
                file(&u.join(dir).join("x"));
            }
            old_all(&u);
        };
        unit(
            "19b3303b94c0caeb",
            [("lib-serde", SERDE_LIB), ("lib-serde.json", SERDE_LIB_JSON)],
            &["out"],
        );
        unit(
            "623dc7e233f8ee5d",
            [(&run, SERDE_RUN), (&format!("{run}.json"), SERDE_RUN_JSON)],
            &["out", "run"],
        );
        unit(
            "d229b296255535df",
            [
                (build, SERDE_BUILD),
                (&format!("{build}.json"), SERDE_BUILD_JSON),
            ],
            &["out"],
        );
        // The lib was just rebuilt: its build script's run and compile stay with it.
        let lib = serde.join("19b3303b94c0caeb");
        file(&lib.join("out/libserde-19b3303b94c0caeb.rmeta"));
        assert!(stale_rel(&p).is_empty());
        old_all(&lib);
        assert_eq!(
            stale_rel(&p),
            [
                "build/serde/19b3303b94c0caeb",
                "build/serde/623dc7e233f8ee5d",
                "build/serde/d229b296255535df"
            ]
        );
    }

    #[test]
    fn fingerprint_twins_in_both_layouts_are_all_kept() {
        let d = tmp("twins");
        let p = target(&d.0).join("debug");
        let fa = p.join(".fingerprint/a-0123456789abcdef");
        fs::write(fa.join("lib-a"), le_hex(7)).unwrap();
        old(&fa.join("lib-a"));
        old(&fa);
        new_unit(&p, "m", HA, 7, &[], true);
        new_unit(&p, "n", HB, 7, &[], true);
        fs::write(
            p.join(".fingerprint/b-fedcba9876543210/lib-b.json"),
            r#"{"deps":[[1,"a",false,7]]}"#,
        )
        .unwrap();
        assert_eq!(stale_rel(&p), ["incremental/a-0abc"]);
    }

    #[test]
    fn a_new_layout_only_profile_cleans_incremental_and_finals() {
        let d = tmp("newfinals");
        let main = d.0.join("main");
        fs::create_dir_all(main.join(".git/worktrees/w")).unwrap();
        fs::write(main.join(".git/worktrees/w/commondir"), "../..\n").unwrap();
        let wt = d.0.join("w");
        let t = new_target(&wt);
        let p = t.join("debug");
        new_unit(&p, "a", HA, 1, &[], false);
        file(&p.join("incremental/a-0abc/s-1/x"));
        old_all(&p.join("incremental/a-0abc"));
        file(&p.join("app"));
        old(&p.join("app"));
        let m = Matcher::new(&[], &[], None).unwrap();
        let entries = |keep| {
            collect(vec![(t.clone(), "r".into())], &m, CUTOFF, keep)[0]
                .entries
                .clone()
        };
        assert_eq!(entries(KEEP), [p.join("incremental/a-0abc")]);
        let none = KeepFinal {
            debug: false,
            release: false,
            others: false,
        };
        assert_eq!(entries(none), [p.join("app"), p.join("incremental/a-0abc")]);
        // In a git worktree the finals go whatever `keep` says.
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/w").display()),
        )
        .unwrap();
        assert_eq!(entries(KEEP), [p.join("app"), p.join("incremental/a-0abc")]);
    }

    #[test]
    fn a_keep_all_profile_keeps_new_units_and_orphans() {
        let d = tmp("newkeepall");
        let t = target(&d.0);
        let r = t.join("release");
        file(&r.join(".cargo-lock"));
        new_unit(&r, "a", HA, 1, &[], true);
        file(&r.join(format!("build/c/{HC}/out/x")));
        old_all(&r.join(format!("build/c/{HC}")));
        let m = Matcher::new(&[], &["release".to_owned()], None).unwrap();
        let got = collect(vec![(t.clone(), "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].skipped.is_empty(), "{:?}", got[0].skipped);
        assert!(
            got[0]
                .entries
                .contains(&t.join("debug/.fingerprint/a-0123456789abcdef"))
        );
        assert!(!got[0].entries.iter().any(|e| e.starts_with(&r)));
    }

    #[test]
    fn an_exclude_on_the_package_keeps_its_units() {
        let d = tmp("newexclude");
        let t = new_target(&d.0);
        let p = t.join("debug");
        new_unit(&p, "a", HA, 1, &[], true);
        new_unit(&p, "b", HB, 2, &[], false);
        new_unit(&p, "c", HC, 3, &[], true);
        let m = Matcher::new(&[], &["a".to_owned()], None).unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert_eq!(got[0].entries, [p.join(format!("build/c/{HC}"))]);
    }

    #[test]
    fn a_build_script_run_unit_is_fresh_by_its_run_dir() {
        let d = tmp("newrun");
        let p = new_target(&d.0).join("debug");
        for (k, h) in [HA, HB].into_iter().enumerate() {
            let u = p.join("build/a").join(h);
            let f = u.join("fingerprint/run-build-script-build-script-build");
            file(&f);
            fs::write(&f, le_hex(k as u64 + 1)).unwrap();
            file(&u.join("out/x"));
            file(&u.join("run/stdout"));
            old_all(&u);
        }
        // The build script of `HA` just ran again.
        file(&p.join(format!("build/a/{HA}/run/stdout")));
        assert_eq!(stale_rel(&p), [format!("build/a/{HB}")]);
    }

    #[test]
    fn symlinked_package_and_hash_dirs_are_not_walked() {
        let d = tmp("newlink");
        let p = new_target(&d.0).join("debug");
        let outside = d.0.join("outside");
        new_unit(&outside, "l", HA, 1, &[], true);
        fs::create_dir_all(p.join("build/a")).unwrap();
        std::os::unix::fs::symlink(outside.join("build/l"), p.join("build/l")).unwrap();
        std::os::unix::fs::symlink(
            outside.join(format!("build/l/{HA}")),
            p.join(format!("build/a/{HB}")),
        )
        .unwrap();
        new_unit(&p, "a", HC, 3, &[], true);
        assert_eq!(stale_rel(&p), [format!("build/a/{HC}")]);
    }

    #[test]
    fn a_legacy_build_dir_in_a_mixed_profile_goes_with_its_fingerprint() {
        let d = tmp("mixed");
        let p = target(&d.0).join("debug");
        new_unit(&p, "n", HA, 1, &[], false);
        let got = stale_rel(&p);
        assert!(got.contains(&"build/a-0123456789abcdef".to_owned()));
        assert!(got.contains(&".fingerprint/a-0123456789abcdef".to_owned()));
        assert!(!got.iter().any(|x| x.starts_with("build/n")), "{got:?}");
        // Without its fingerprint dir the new pass does not take it either.
        fs::remove_dir_all(p.join(".fingerprint/a-0123456789abcdef")).unwrap();
        let got = stale_rel(&p);
        assert!(!got.iter().any(|x| x.starts_with("build/")), "{got:?}");
    }

    #[test]
    #[expect(
        clippy::many_single_char_names,
        reason = "test fixture: short path names"
    )]
    fn an_unknown_entry_keeps_the_unit_and_is_noted() {
        let d = tmp("newunknown");
        let t = new_target(&d.0);
        let p = t.join("debug");
        // A stale unit with an entry Cargo 1.100 does not write, and its stale dependency.
        let u = new_unit(&p, "a", HA, 1, &[4], true);
        file(&u.join("extra"));
        old_all(&u);
        new_unit(&p, "e", "4444444444444444", 4, &[], true);
        // A stale orphan with one too.
        let o = p.join(format!("build/c/{HC}"));
        file(&o.join("out/x"));
        file(&o.join("weird"));
        old_all(&o);
        new_unit(&p, "b", HB, 2, &[], true);
        let (got, notes) = stale_entries_with_notes(&[(p.clone(), false)], cutoff(), KEEP).unwrap();
        assert_eq!(rel(&got, &p), [format!("build/b/{HB}")]);
        assert_eq!(notes, [u.clone(), o.clone()]);
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert_eq!(got[0].unknown, [u, o]);
    }

    /// The roots `add_tagged_targets` finds from `start` (canonical) and `tags`.
    fn tagged_roots(start: &[&Path], tags: &[PathBuf]) -> Vec<PathBuf> {
        let mut found: Vec<(PathBuf, String)> = start
            .iter()
            .map(|r| (fs::canonicalize(r).unwrap(), "m".to_owned()))
            .collect();
        add_tagged_targets(&mut found, tags);
        found.into_iter().map(|(p, _)| p).collect()
    }

    #[test]
    fn deep_tagged_targets_are_found() {
        let d = tmp("deep");
        let t = target(&d.0);
        let real = fs::canonicalize(&t).unwrap();
        let deep = [
            "x/y/z",
            "q/a/b/c/e",
            "r/a/b/c/e/f",
            "x/build",
            "x/target/dev-stand/cargo",
        ];
        for r in deep {
            tag(&t.join(r));
        }
        let mut want: Vec<PathBuf> = std::iter::once(real.clone())
            .chain(deep.iter().map(|r| real.join(r)))
            .collect();
        want.sort();
        assert_eq!(tagged_roots(&[&t], &[]), want);
    }

    #[test]
    fn the_deep_scan_skips_profiles_git_node_modules_and_symlinks() {
        let d = tmp("deepskip");
        let t = target(&d.0);
        for r in [
            "debug/foo/bar",
            ".git/x",
            "node_modules/x",
            "w/.git/y",
            "w/node_modules/a/b",
        ] {
            tag(&t.join(r));
        }
        let elsewhere = d.0.join("elsewhere");
        tag(&elsewhere.join("k"));
        std::os::unix::fs::symlink(&elsewhere, t.join("link")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("k"), t.join("klink")).unwrap();
        assert_eq!(tagged_roots(&[&t], &[]), [fs::canonicalize(&t).unwrap()]);
    }

    #[test]
    fn the_depth_limit_counts_from_the_nearest_found_target() {
        let d = tmp("depth");
        let t = target(&d.0);
        let real = fs::canonicalize(&t).unwrap();
        // Depth 8 is found, depth 9 with no target between is not.
        tag(&t.join("1/2/3/4/5/6/7/8"));
        tag(&t.join("a/2/3/4/5/6/7/8/9"));
        // Depth 9 from `t`, 7 from the target `m/m1` between.
        tag(&t.join("m/m1"));
        tag(&t.join("m/m1/1/2/3/4/5/6/7"));
        let got = tagged_roots(&[&t], &[]);
        let mut want = vec![
            real.clone(),
            real.join("1/2/3/4/5/6/7/8"),
            real.join("m/m1"),
            real.join("m/m1/1/2/3/4/5/6/7"),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn a_tagged_descendant_of_a_refused_dir_is_not_a_target() {
        let d = tmp("refused");
        let t = target(&d.0);
        // `x` holds a profile of `t` (like a `<triple>` dir); `x/y` is tagged below it.
        let x = target(&d.0.join("tmp"));
        fs::rename(&x, t.join("x")).unwrap();
        tag(&t.join("x/y"));
        let real = fs::canonicalize(&t).unwrap();
        assert_eq!(tagged_roots(&[&t], &[]), std::slice::from_ref(&real));
        // The same when the walk found both tags.
        let tags = [t.join("x/CACHEDIR.TAG"), t.join("x/y/CACHEDIR.TAG")];
        assert_eq!(tagged_roots(&[&t], &tags), [real]);
    }

    #[test]
    fn a_lockless_new_layout_dir_is_not_walked() {
        let d = tmp("lockless");
        let t = new_target(&d.0);
        let p = t.join("debug");
        let u = new_unit(&p, "a", HA, 1, &[], false);
        fs::remove_file(p.join(".cargo-lock")).unwrap();
        tag(&p.join("incremental"));
        tag(&u.join("out"));
        assert_eq!(tagged_roots(&[&t], &[]), [fs::canonicalize(&t).unwrap()]);
    }

    #[test]
    fn a_tagged_sibling_below_a_refused_ancestor_is_still_a_target() {
        let d = tmp("sibling");
        // A shared tagged `CARGO_TARGET_DIR` parent: it holds the profile of `shared/target`,
        // which does not make its other tagged child part of that target.
        let shared = d.0.join("shared");
        let a = target(&shared);
        tag(&shared);
        tag(&shared.join("b"));
        let real = fs::canonicalize(&shared).unwrap();
        let tags = [shared.join("CACHEDIR.TAG"), shared.join("b/CACHEDIR.TAG")];
        assert_eq!(
            tagged_roots(&[&a], &tags),
            [real.join("b"), real.join("target")]
        );
        // Inside a found target the scan passes such a dir and finds its tagged siblings.
        let r = target(&d.0.join("r"));
        tag(&r.join("m"));
        let cargo = target(&r.join("m"));
        fs::rename(&cargo, r.join("m/cargo")).unwrap();
        tag(&r.join("m/other"));
        let rr = fs::canonicalize(&r).unwrap();
        assert_eq!(
            tagged_roots(&[&r, &r.join("m/cargo")], &[]),
            [rr.clone(), rr.join("m/cargo"), rr.join("m/other")]
        );
    }

    #[test]
    fn a_tagged_nested_target_with_its_own_triple_keeps_its_host_units() {
        let d = tmp("nestedtriple");
        let t = target(&d.0);
        // `t/x` is tagged with a host profile and a `<triple>` profile of its own.
        let x = t.join("x");
        tag(&x);
        let dep = x.join("debug/.fingerprint/dep-00000000000000aa");
        file(&dep.join("lib-dep"));
        fs::write(dep.join("lib-dep"), le_hex(5)).unwrap();
        file(&x.join("debug/.cargo-lock"));
        old_all(&dep);
        let tri = x.join("tri/debug");
        let user = tri.join(".fingerprint/user-00000000000000bb");
        file(&user.join("lib-user.json"));
        fs::write(
            user.join("lib-user.json"),
            r#"{"deps":[[1,"dep",false,5]]}"#,
        )
        .unwrap();
        file(&tri.join(".cargo-lock"));
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(vec![(t.clone(), "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].skipped.is_empty(), "{:?}", got[0].skipped);
        assert!(!got[0].entries.contains(&dep), "{:?}", got[0].entries);
        drop(got);
        // A build in the triple profile skips the whole target.
        let held = File::open(tri.join(".cargo-lock")).unwrap();
        held.lock().unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].entries.is_empty() && got[0].locks.is_empty());
        assert_eq!(got[0].skipped.len(), 1, "{:?}", got[0].skipped);
    }

    #[test]
    fn a_lockless_new_layout_profile_skips_the_target() {
        let d = tmp("locklessprof");
        let t = target(&d.0);
        new_unit(&t.join("release"), "a", HA, 1, &[], true);
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(vec![(t.clone(), "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].entries.is_empty(), "{:?}", got[0].entries);
        assert_eq!(
            got[0].skipped,
            [(t.join("release"), "no Cargo lock file".to_owned())]
        );
    }

    #[test]
    fn a_non_utf8_or_unlisted_name_is_an_unknown_unit_entry() {
        use std::os::unix::ffi::OsStrExt;
        // APFS refuses such names (EILSEQ), so the check is tested on the name alone.
        assert!(!is_unit_entry(std::ffi::OsStr::from_bytes(b"\xff")));
        assert!(!is_unit_entry(std::ffi::OsStr::new("extra")));
        for n in UNIT_ENTRIES {
            assert!(is_unit_entry(std::ffi::OsStr::new(n)));
        }
    }

    /// Gives `0` its mode back when dropped (before `Tmp` removes the tree).
    struct Mode(PathBuf, u32);
    impl Drop for Mode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1)).ok();
        }
    }

    #[test]
    fn an_unlistable_fingerprint_dir_deletes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("unlistable");
        let p = new_target(&d.0).join("debug");
        let u = new_unit(&p, "a", HA, 1, &[], false);
        new_unit(&p, "b", HB, 2, &[], true);
        let fp = u.join("fingerprint");
        let _restore = Mode(fp.clone(), 0o755);
        fs::set_permissions(&fp, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(stale_entries(&[(p, false)], cutoff(), KEEP).is_err());
    }

    #[test]
    fn a_nested_target_with_cross_profiles_below_a_refused_dir_is_left_alone() {
        let d = tmp("nestedcross");
        let t = target(&d.0);
        let x = t.join("x");
        tag(&x);
        file(&x.join("debug/.fingerprint/own-00000000000000cc/lib-own"));
        file(&x.join("debug/.cargo-lock"));
        // `x/cargo`: a nested target with a host and a cross profile of its own.
        let cargo = x.join("cargo");
        tag(&cargo);
        let dep = cargo.join("debug/.fingerprint/dep-00000000000000aa");
        file(&dep.join("lib-dep"));
        fs::write(dep.join("lib-dep"), le_hex(5)).unwrap();
        file(&cargo.join("debug/.cargo-lock"));
        old_all(&dep);
        let tri = cargo.join("tri/debug");
        let user = tri.join(".fingerprint/user-00000000000000bb");
        file(&user.join("lib-user.json"));
        fs::write(
            user.join("lib-user.json"),
            r#"{"deps":[[1,"dep",false,5]]}"#,
        )
        .unwrap();
        file(&tri.join(".cargo-lock"));
        let m = Matcher::new(&[], &[], None).unwrap();
        let got = collect(vec![(t, "r".into())], &m, CUTOFF, KEEP);
        assert!(got[0].skipped.is_empty(), "{:?}", got[0].skipped);
        assert!(
            !got[0].entries.iter().any(|e| e.starts_with(&cargo)),
            "{:?}",
            got[0].entries
        );
    }
}
