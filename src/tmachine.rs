//! `tmachine-clean`: the local Time Machine snapshots of the internal data volume, listed or
//! (`--apply`) deleted through `/usr/bin/tmutil`; `fs_snapshot_delete(2)` needs an Apple
//! entitlement. Works without a config, a lock and a log, so a run under sudo leaves no
//! root-owned file in the user's home.

use crate::progress::human;
use crate::{normalize, shell_quote, sys};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const TMUTIL: &str = "/usr/bin/tmutil";
/// The only volume touched. `deletelocalsnapshots` gets this mount point, never a date: a date
/// deletes on every mounted disk.
const VOLUME: &str = "/System/Volumes/Data";
const PREFIX: &str = "com.apple.TimeMachine.";
const SUFFIX: &str = ".local";
/// First line `listlocalsnapshots` prints.
const HEADER: &str = "Snapshots for ";

/// Snapshots of [`VOLUME`] as `tmutil listlocalsnapshots` names them.
#[derive(Debug, Default, PartialEq, Eq)]
struct Listing {
    /// Local Time Machine snapshots, in tmutil's order.
    local: Vec<String>,
    /// Names of any other kind (an OS update's), never touched.
    other: Vec<String>,
}

/// What a deletion left behind, from a second listing and not from tmutil's exit status.
#[derive(Debug, PartialEq, Eq)]
struct Deleted {
    gone: usize,
    /// Listed before and still there.
    left: Vec<String>,
    /// What tmutil said, except its lines and bare names of deleted snapshots: why one stayed.
    said: Option<String>,
}

/// Output without the header, or with a line that is neither it nor one word, is an error, so
/// output this version does not know never reads as "no snapshots".
fn parse(stdout: &str) -> Result<Listing, String> {
    let mut out = Listing::default();
    let mut header = false;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with(HEADER) {
            header = true;
            continue;
        }
        if line.contains(char::is_whitespace) {
            return Err(format!("unexpected output of {TMUTIL}: `{line}`"));
        }
        if line.starts_with(PREFIX) && line.ends_with(SUFFIX) {
            out.local.push(line.to_owned());
        } else {
            out.other.push(line.to_owned());
        }
    }
    if !header {
        return Err(format!("unexpected output of {TMUTIL}: no `{HEADER}` line"));
    }
    Ok(out)
}

/// Runs `tmutil <args>` and returns its stdout; `Err` carries the exit status and all it printed.
fn tmutil(args: &[&str]) -> Result<String, String> {
    let out = Command::new(TMUTIL)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {TMUTIL}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        // Passed on as is: why a snapshot stayed may be said here only.
        write!(io::stderr(), "{stderr}").ok();
        return Ok(stdout.into_owned());
    }
    let said: Vec<&str> = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    Err(format!(
        "{TMUTIL} {}: {} {}",
        args.join(" "),
        out.status,
        said.join(" | ")
    ))
}

fn list(run: &impl Fn(&[&str]) -> Result<String, String>) -> Result<Listing, String> {
    parse(&run(&["listlocalsnapshots", VOLUME])?)
}

/// Deletes every local snapshot of [`VOLUME`], then lists again: only a snapshot of `before`
/// that is no longer listed counts as gone, whatever tmutil's exit status was.
fn delete(
    before: &[String],
    run: &impl Fn(&[&str]) -> Result<String, String>,
) -> Result<Deleted, String> {
    let said = match run(&["deletelocalsnapshots", VOLUME]) {
        Ok(text) => {
            let rest: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("Deleted "))
                // On success tmutil also lists the bare names of what it deleted.
                .filter(|l| !l.starts_with(PREFIX) || l.contains(char::is_whitespace))
                .collect();
            (!rest.is_empty()).then(|| rest.join(" | "))
        }
        Err(e) => Some(e),
    };
    let after = list(run).map_err(|e| {
        let first = said.as_ref().map_or_else(String::new, |d| format!("{d}; "));
        format!("{first}what was deleted is unknown, listing again failed: {e}")
    })?;
    let left: Vec<String> = before
        .iter()
        .filter(|n| after.local.contains(n))
        .cloned()
        .collect();
    Ok(Deleted {
        gone: before.len() - left.len(),
        left,
        said,
    })
}

/// `YYYY-MM-DD HH:MM:SS` of a name's `YYYY-MM-DD-HHMMSS`, `-` for any other shape.
fn taken_at(name: &str) -> String {
    let stamp = name
        .strip_prefix(PREFIX)
        .and_then(|n| n.strip_suffix(SUFFIX))
        .unwrap_or_default();
    match stamp.rsplit_once('-') {
        Some((day, t)) if t.len() == 6 && t.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{day} {}:{}:{}", &t[..2], &t[2..4], &t[4..])
        }
        _ => "-".to_owned(),
    }
}

fn write_rows(w: &mut impl Write, names: &[String]) {
    for n in names {
        writeln!(w, "  {:<19}  {n}", taken_at(n)).ok();
    }
}

/// The command that repeats the deletion as root: sudo may not search `~/.local/bin`, so the
/// binary is named by its absolute path.
fn sudo_command(exe: &Path) -> String {
    format!(
        "sudo {} tmachine-clean --apply",
        shell_quote(&exe.to_string_lossy())
    )
}

/// Free space for display only: APFS gives a deleted snapshot's blocks back in the background.
fn free_space() -> String {
    sys::statfs(Path::new(VOLUME)).map_or_else(|_| "unknown".to_owned(), |i| human(i.bavail_bytes))
}

/// The whole command; `false` when a listed snapshot is still there after `apply`, `Err` when
/// the snapshots could not be listed. `sudo` is the command to suggest when rights may be
/// missing. A closed `out` or `err` never hides the result: writes to them may fail.
fn report(
    apply: bool,
    sudo: Option<&str>,
    run: &impl Fn(&[&str]) -> Result<String, String>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<bool, String> {
    let hint = sudo.filter(|_| apply).map_or_else(String::new, |s| {
        format!("\nif rights are missing, run: {s}")
    });
    let found = list(run).map_err(|e| format!("{e}{hint}"))?;
    if !found.other.is_empty() {
        writeln!(out, "other snapshots, not listed: {}", found.other.len()).ok();
    }
    if found.local.is_empty() {
        writeln!(out, "no local Time Machine snapshots on {VOLUME}").ok();
        return Ok(true);
    }
    let total = found.local.len();
    writeln!(out, "local Time Machine snapshots on {VOLUME}: {total}").ok();
    write_rows(out, &found.local);
    let free = free_space();
    if !apply {
        writeln!(
            out,
            "free space: {free}\n\
             nothing was changed; `tmachine-clean --apply` deletes all of them for good"
        )
        .ok();
        return Ok(true);
    }
    let done = delete(&found.local, run).map_err(|e| format!("{e}{hint}"))?;
    writeln!(
        out,
        "deleted {} of {total}\n\
         free space: {free} -> {} (APFS may go on freeing blocks for a while)",
        done.gone,
        free_space()
    )
    .ok();
    if let Some(said) = &done.said {
        writeln!(err, "{said}").ok();
    }
    if done.left.is_empty() {
        return Ok(true);
    }
    writeln!(err, "still there: {} of {total}", done.left.len()).ok();
    write_rows(err, &done.left);
    if !hint.is_empty() {
        writeln!(err, "{}", hint.trim_start()).ok();
    }
    Ok(false)
}

/// `tmachine-clean`: exit 1 when a listed snapshot is still there after `--apply`.
pub(crate) fn clean(apply: bool) -> Result<ExitCode, String> {
    let sudo = (sys::effective_uid() != 0).then(|| {
        let exe = std::env::current_exe()
            .map_or_else(|_| PathBuf::from("auto-compress-apfs"), |p| normalize(&p));
        sudo_command(&exe)
    });
    let ok = report(
        apply,
        sudo.as_deref(),
        &tmutil,
        &mut io::stdout(),
        &mut io::stderr(),
    )?;
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
#[path = "tmachine.tests.rs"]
mod tests;
