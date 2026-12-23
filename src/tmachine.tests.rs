use super::*;
use std::cell::RefCell;

const A: &str = "com.apple.TimeMachine.2026-12-22-015243.local";
const B: &str = "com.apple.TimeMachine.2026-12-23-023923.local";

fn listing(names: &[&str]) -> String {
    format!("Snapshots for disk {VOLUME}:\n{}\n", names.join("\n"))
}

fn names(n: &[&str]) -> Vec<String> {
    n.iter().map(|&s| s.to_owned()).collect()
}

/// `delete` of [A, B] against a scripted tmutil; also returns the calls it got.
fn delete_with(
    deletion: Result<&str, &str>,
    relist: Result<&str, &str>,
) -> (Result<Deleted, String>, Vec<String>) {
    let calls = RefCell::new(Vec::new());
    let run = |args: &[&str]| {
        calls.borrow_mut().push(args.join(" "));
        let reply = if args[0] == "deletelocalsnapshots" {
            deletion
        } else {
            relist
        };
        reply.map(str::to_owned).map_err(str::to_owned)
    };
    let out = delete(&names(&[A, B]), &run);
    (out, calls.into_inner())
}

#[test]
fn parse_keeps_only_local_time_machine_names() {
    let other = "com.apple.os.update-0123ABCD";
    let backup = "com.apple.TimeMachine.2026-12-22-015243.backup";
    let l = parse(&listing(&[A, other, backup, B])).unwrap();
    assert_eq!(l.local, names(&[A, B]));
    assert_eq!(l.other, names(&[other, backup]));
    assert_eq!(parse(&listing(&[])).unwrap(), Listing::default());
}

#[test]
fn parse_refuses_unknown_output() {
    let e = parse("Something went wrong\n").unwrap_err();
    assert!(e.contains("Something went wrong"), "{e}");
    // No header: an empty or changed listing is not "no snapshots".
    assert!(parse("").is_err());
    assert!(parse(&format!("{A}\n")).is_err());
}

#[test]
fn a_failed_list_is_an_error() {
    let run = |_: &[&str]| Err("denied".to_owned());
    assert_eq!(list(&run).unwrap_err(), "denied");
}

#[test]
fn deletes_by_mount_point_and_lists_again() {
    let (out, calls) = delete_with(Ok(""), Ok(&listing(&[])));
    let want = Deleted {
        gone: 2,
        left: vec![],
        said: None,
    };
    assert_eq!(out.unwrap(), want);
    assert_eq!(
        calls,
        [
            format!("deletelocalsnapshots {VOLUME}"),
            format!("listlocalsnapshots {VOLUME}")
        ]
    );
}

#[test]
fn a_snapshot_still_listed_is_left_even_when_tmutil_succeeds() {
    let (out, _) = delete_with(Ok("Deleted local snapshot"), Ok(&listing(&[B])));
    let out = out.unwrap();
    assert_eq!((out.gone, out.left), (1, names(&[B])));
}

#[test]
fn a_tmutil_failure_does_not_hide_what_is_gone() {
    let (out, _) = delete_with(Err("exit status: 1"), Ok(&listing(&[])));
    let out = out.unwrap();
    assert_eq!((out.gone, out.left.len()), (2, 0));
    assert_eq!(out.said.as_deref(), Some("exit status: 1"));
}

#[test]
fn a_snapshot_made_meanwhile_is_not_counted_as_left() {
    let new = "com.apple.TimeMachine.2026-12-23-120000.local";
    let (out, _) = delete_with(Ok(""), Ok(&listing(&[new])));
    let out = out.unwrap();
    assert_eq!((out.gone, out.left.len()), (2, 0));
}

#[test]
fn a_failed_second_list_says_the_result_is_unknown() {
    let (out, _) = delete_with(Err("needs root"), Err("denied"));
    let e = out.unwrap_err();
    assert!(
        e.starts_with("needs root; ") && e.contains("unknown") && e.ends_with("denied"),
        "{e}"
    );
}

#[test]
fn rows_show_the_date_of_a_name() {
    let mut out = Vec::new();
    write_rows(&mut out, &names(&[A]));
    let want = format!("  2026-12-22 01:52:43  {A}\n");
    assert_eq!(String::from_utf8(out).unwrap(), want);
}

#[test]
fn sudo_command_names_the_binary_by_absolute_path() {
    assert_eq!(
        sudo_command(Path::new("/Users/x/.local/bin/auto-compress-apfs")),
        format!(
            "sudo {} tmachine-clean --apply",
            shell_quote("/Users/x/.local/bin/auto-compress-apfs")
        )
    );
}

/// A closed pipe.
struct Broken;

impl Write for Broken {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// tmutil with `before` listed first, `after` once a deletion (answered by `deletion`) was asked.
fn scripted<'a>(
    before: &'a str,
    deletion: Result<&'a str, &'a str>,
    after: Result<&'a str, &'a str>,
    calls: &'a RefCell<Vec<String>>,
) -> impl Fn(&[&str]) -> Result<String, String> + 'a {
    move |args| {
        let reply = if args[0] == "deletelocalsnapshots" {
            deletion
        } else if calls.borrow().is_empty() {
            Ok(before)
        } else {
            after
        };
        calls.borrow_mut().push(args[0].to_owned());
        reply.map(str::to_owned).map_err(str::to_owned)
    }
}

#[test]
fn preview_never_asks_for_a_deletion() {
    let calls = RefCell::new(Vec::new());
    let two = listing(&[A, B]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let run = scripted(&two, Ok(""), Ok(&two), &calls);
    assert_eq!(
        report(false, Some("sudo x"), &run, &mut out, &mut err),
        Ok(true)
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains(A) && text.contains(B) && text.contains("nothing was changed"));
    assert!(err.is_empty() && !text.contains("sudo"), "{text}");
    assert_eq!(*calls.borrow(), ["listlocalsnapshots"]);
}

#[test]
fn apply_with_nothing_listed_asks_for_no_deletion() {
    let calls = RefCell::new(Vec::new());
    let none = listing(&["com.apple.os.update-01"]);
    let mut out = Vec::new();
    let run = scripted(&none, Ok(""), Ok(&none), &calls);
    assert_eq!(report(true, None, &run, &mut out, &mut Broken), Ok(true));
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("no local Time Machine")
    );
    assert_eq!(*calls.borrow(), ["listlocalsnapshots"]);
}

#[test]
fn apply_says_why_a_snapshot_stayed_and_how_to_retry() {
    let calls = RefCell::new(Vec::new());
    let (two, one) = (listing(&[A, B]), listing(&[B]));
    let said = "Deleted local snapshot '2026'\nSnapshot in use: B\n";
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let run = scripted(&two, Ok(said), Ok(&one), &calls);
    assert_eq!(
        report(true, Some("sudo x"), &run, &mut out, &mut err),
        Ok(false)
    );
    assert!(String::from_utf8(out).unwrap().contains("deleted 1 of 2"));
    let err = String::from_utf8(err).unwrap();
    assert!(
        err.starts_with("Snapshot in use: B\nstill there: 1 of 2\n"),
        "{err}"
    );
    assert!(err.contains(B) && !err.contains(A), "{err}");
    assert!(err.ends_with("run: sudo x\n"), "{err}");
}

#[test]
fn closed_pipes_do_not_change_the_verdict() {
    let two = listing(&[A, B]);
    for (after, want) in [(listing(&[]), true), (listing(&[B]), false)] {
        let calls = RefCell::new(Vec::new());
        let run = scripted(&two, Ok(""), Ok(&after), &calls);
        assert_eq!(report(true, None, &run, &mut Broken, &mut Broken), Ok(want));
    }
}

#[test]
fn an_unknown_result_carries_the_retry_command_unless_root() {
    let two = listing(&[A, B]);
    for (sudo, hinted) in [(Some("sudo x"), true), (None, false)] {
        let calls = RefCell::new(Vec::new());
        // An empty second listing proves nothing.
        let run = scripted(&two, Err("needs root"), Ok(""), &calls);
        let e = report(true, sudo, &run, &mut Broken, &mut Broken).unwrap_err();
        assert!(
            e.starts_with("needs root; ") && e.contains("unknown"),
            "{e}"
        );
        assert_eq!(e.ends_with("run: sudo x"), hinted, "{e}");
    }
}

/// macOS 27.2 prints the bare names of the deleted snapshots; they are no message.
#[test]
fn bare_names_of_deleted_snapshots_are_not_repeated() {
    let calls = RefCell::new(Vec::new());
    let (two, none) = (listing(&[A, B]), listing(&[]));
    let said = format!("{B}\n{A}\n");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let run = scripted(&two, Ok(&said), Ok(&none), &calls);
    assert_eq!(report(true, None, &run, &mut out, &mut err), Ok(true));
    assert_eq!(String::from_utf8(err).unwrap(), "");
    // A name with a reason is one.
    let reason = format!("{B}: in use");
    let (done, _) = delete_with(Ok(&reason), Ok(&listing(&[B])));
    assert_eq!(done.unwrap().said, Some(reason));
}
