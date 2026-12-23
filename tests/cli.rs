//! Integration tests for plain mode and exit codes.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn hem() -> Command {
    Command::new(env!("CARGO_BIN_EXE_hem"))
}

fn testdata(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = hem()
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("run hem");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn plain_prints_every_line_when_piped() {
    let p = testdata("sample-plain.log");
    let (code, out, _) = run(&[p.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 17);
    assert!(out.starts_with("2026-10-13 10:02:11.204 INFO"));
}

#[test]
fn level_filter_keeps_continuation_lines() {
    let p = testdata("sample-plain.log");
    let (code, out, _) = run(&[p.to_str().unwrap(), "--level", "error", "--plain"]);
    assert_eq!(code, 0);
    // 5 ERROR + 1 ERROR with 4 trace lines + 1 FATAL = 10
    assert_eq!(out.lines().count(), 10, "{out}");
    assert!(out.contains("\tat com.example.worker"));
    assert!(!out.contains("INFO"));
}

#[test]
fn include_exclude_and_literal() {
    let p = testdata("sample-plain.log");
    let (code, out, _) = run(&[
        p.to_str().unwrap(),
        "--filter",
        "logged in",
        "-x",
        "alice",
        "--plain",
    ]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 1);
    assert!(out.contains("bob"));
    let (code, out, _) = run(&[
        p.to_str().unwrap(),
        "--filter",
        "(812ms)",
        "--literal",
        "--plain",
    ]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 1);
}

#[test]
fn field_predicates_on_json() {
    let p = testdata("sample-json.log");
    let (code, out, _) = run(&[p.to_str().unwrap(), "--field", "status>=500", "--plain"]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 3, "{out}");
    let (code, out, _) = run(&[p.to_str().unwrap(), "--field", "user=carol", "--plain"]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 1, "{out}");
}

#[test]
fn since_until_time_range() {
    let p = testdata("sample-plain.log");
    let (code, out, _) = run(&[
        p.to_str().unwrap(),
        "--since",
        "2026-10-13T10:02:16Z",
        "--until",
        "2026-10-13T10:02:18Z",
        "--plain",
    ]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 3, "{out}");
}

#[test]
fn collapse_flag_adds_counts() {
    let p = testdata("sample-plain.log");
    let (code, out, _) = run(&[p.to_str().unwrap(), "--collapse", "--plain"]);
    assert_eq!(code, 0);
    assert!(out.contains("×4 2026-10-13 10:02:15.001 ERROR"), "{out}");
    assert_eq!(out.lines().count(), 14, "{out}");
}

#[test]
fn collapse_never_hides_a_change_of_level() {
    let dir = tempfile::tempdir().unwrap();
    // nginx: the 502 has the same shape as the 200s around it.
    let p = dir.path().join("access.log");
    let mut text = String::new();
    for i in 0..9 {
        let status = if i == 5 { 502 } else { 200 };
        text.push_str(&format!(
            "10.0.0.1 - - [13/Oct/2026:13:55:{i:02} +0000] \"GET /api HTTP/1.1\" {status} 512 \"-\" \"curl\"\n"
        ));
    }
    std::fs::write(&p, text).unwrap();
    let (code, out, err) = run(&[p.to_str().unwrap(), "--collapse", "--plain"]);
    assert_eq!(code, 0, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(lines[0].starts_with("×5 "), "{out}");
    assert!(lines[1].contains(" 502 "), "{out}");
    assert!(lines[2].starts_with("×3 "), "{out}");

    // pino: numeric levels are masked like any other number.
    let p = dir.path().join("app.log");
    let mut text = String::new();
    for i in 0..6 {
        let level = if i == 3 { 50 } else { 30 };
        text.push_str(&format!(
            "{{\"level\":{level},\"time\":17918857{i:02}000,\"msg\":\"job finished\"}}\n"
        ));
    }
    std::fs::write(&p, text).unwrap();
    let (code, out, err) = run(&[p.to_str().unwrap(), "--collapse", "--plain"]);
    assert_eq!(code, 0, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(lines[1].contains("\"level\":50"), "{out}");
}

#[test]
fn times_to_the_minute() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("cron.log");
    std::fs::write(
        &p,
        "2026-10-13 10:29 INFO one\n2026-10-13 10:30 INFO two\n2026-10-13 10:31 INFO three\n",
    )
    .unwrap();
    let (code, out, err) = run(&[
        p.to_str().unwrap(),
        "--since",
        "2026-10-13 10:30",
        "--plain",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.lines().count(), 2, "{out}");
    assert!(out.starts_with("2026-10-13 10:30 INFO two"), "{out}");
}

#[test]
fn a_file_name_with_brackets_is_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("app[1].log");
    std::fs::write(&p, "INFO hello\n").unwrap();
    let (code, out, err) = run(&[p.to_str().unwrap(), "--plain"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "INFO hello\n");
}

#[test]
fn debug_flag_does_not_swallow_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.log");
    let b = dir.path().join("b.log");
    std::fs::write(&a, "INFO from a\n").unwrap();
    std::fs::write(&b, "INFO from b\n").unwrap();
    let out = hem()
        .args([
            "--plain",
            "--debug",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
        ])
        .env("NO_COLOR", "1")
        .current_dir(dir.path())
        .output()
        .expect("run hem");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("from a") && text.contains("from b"), "{text}");
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "INFO from a\n");
}

#[test]
fn stdin_source() {
    let mut child = hem()
        .args(["--level", "warn", "--plain"])
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            std::fs::read(testdata("sample-logfmt.log"))
                .unwrap()
                .as_slice(),
        )
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.lines().count(), 3, "{text}");
}

#[test]
fn merge_interleaves_sources() {
    let a = testdata("sample-json.log");
    let b = testdata("sample-plain.log");
    let (code, out, _) = run(&[
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        "--merge",
        "--plain",
    ]);
    assert_eq!(code, 0);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 27, "{out}");
    assert!(
        lines[0].starts_with("sample-jso") || lines[0].starts_with("sample-pla"),
        "{}",
        lines[0]
    );
    // The plain file's 10:02:11.204 line comes right after the json 10:02:11.204 line.
    let pos_json = lines
        .iter()
        .position(|l| l.contains("server started\",\"port\""))
        .unwrap();
    let pos_plain = lines
        .iter()
        .position(|l| l.contains("[api] server started"))
        .unwrap();
    assert!(pos_json < pos_plain);
}

#[test]
fn templates_subcommand() {
    let p = testdata("sample-plain.log");
    let (code, out, _) = run(&["templates", p.to_str().unwrap(), "-n", "5"]);
    assert_eq!(code, 0);
    assert!(out.contains("count"), "{out}");
    assert!(out.contains("connection reset by peer"), "{out}");
    let (code, out, _) = run(&["templates", p.to_str().unwrap(), "--json", "-n", "2"]);
    assert_eq!(code, 0);
    assert!(
        out.lines().all(|l| l.starts_with('{') && l.ends_with('}')),
        "{out}"
    );
}

#[test]
fn glob_expansion() {
    let pat = testdata("sample-*.log");
    let (code, out, _) = run(&[pat.to_str().unwrap(), "--plain"]);
    assert_eq!(code, 0);
    assert!(out.lines().count() > 40, "{out}");
}

#[test]
fn exit_codes() {
    let (code, _, err) = run(&["--definitely-not-a-flag"]);
    assert_eq!(code, 2, "{err}");
    let (code, _, err) = run(&["/definitely/missing/file.log", "--plain"]);
    assert_eq!(code, 1);
    assert!(err.contains("cannot open"), "{err}");
    let p = testdata("sample-plain.log");
    let (code, _, err) = run(&[p.to_str().unwrap(), "--filter", "(", "--plain"]);
    assert_eq!(code, 1);
    assert!(err.contains("invalid regex"), "{err}");
    let (code, _, err) = run(&[p.to_str().unwrap(), "--level", "loud", "--plain"]);
    assert_eq!(code, 2, "{err}");
    let (code, _, err) = run(&[p.to_str().unwrap(), "--format", "xml", "--plain"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("unknown format"), "{err}");
}

#[test]
fn bad_config_names_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, "[defaults]\ncollaps = true\n").unwrap();
    let p = testdata("sample-plain.log");
    let (code, _, err) = run(&[
        p.to_str().unwrap(),
        "--config",
        cfg.to_str().unwrap(),
        "--plain",
    ]);
    assert_eq!(code, 1);
    assert!(err.contains("collaps"), "{err}");
    assert!(err.contains("line 2"), "{err}");
}

#[test]
fn preset_and_custom_format_from_config() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    std::fs::write(
        &cfg,
        "[presets.errs]\nlevel = \"error\"\n\n[formats.bracket]\nbase = \"plain\"\nlevel_regex = \"<(\\\\w+)>\"\n",
    )
    .unwrap();
    let p = testdata("sample-plain.log");
    let (code, out, err) = run(&[
        p.to_str().unwrap(),
        "--config",
        cfg.to_str().unwrap(),
        "--preset",
        "errs",
        "--plain",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.lines().count(), 10, "{out}");
    let log = dir.path().join("custom.log");
    std::fs::write(
        &log,
        "2026-10-13 10:00:00 <boom> one\n2026-10-13 10:00:01 <ok> two\n",
    )
    .unwrap();
    let (code, out, err) = run(&[
        log.to_str().unwrap(),
        "--config",
        cfg.to_str().unwrap(),
        "--format",
        "bracket",
        "--level",
        "error",
        "--plain",
    ]);
    assert_eq!(code, 0, "{err}");
    // "boom" is not a level name, so nothing is at error level.
    assert_eq!(out.lines().count(), 0, "{out}");
}

#[test]
fn handles_binary_garbage_and_crlf() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("junk.log");
    let mut data = Vec::new();
    data.extend_from_slice(b"ok line\r\n");
    data.extend((0..=255u8).cycle().take(5000));
    data.extend_from_slice(b"\r\nERROR after junk\r\n");
    std::fs::write(&log, &data).unwrap();
    let (code, out, _) = run(&[log.to_str().unwrap(), "--level", "error", "--plain"]);
    assert_eq!(code, 0);
    assert!(out.contains("ERROR after junk"), "{out}");
    let (code, _, _) = run(&["templates", log.to_str().unwrap()]);
    assert_eq!(code, 0);
}

#[test]
fn gzip_source_is_decompressed() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let gz = dir.path().join("sample.log.gz");
    let raw = std::fs::read(testdata("sample-plain.log")).unwrap();
    let f = std::fs::File::create(&gz).unwrap();
    let mut enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
    enc.write_all(&raw).unwrap();
    enc.finish().unwrap();
    let (code, out, err) = run(&[gz.to_str().unwrap(), "--plain"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.lines().count(), 17, "{out}");
}

#[test]
fn merging_many_files_prints_every_line() {
    // Regression: with several sources the merge was still running when
    // the view processed its first batch, and the view (and plain output)
    // stopped after 32 768 lines.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut paths = Vec::new();
    for f in 0..12 {
        let p = dir.path().join(format!("svc{f}.log"));
        let mut file = std::fs::File::create(&p).expect("create");
        for i in 0..20_000 {
            writeln!(
                file,
                "2026-10-13 10:{:02}:{:02}.{:03} INFO svc{f} line {i}",
                i / 6000,
                (i / 100) % 60,
                (i % 100) * 10 + f
            )
            .expect("write");
        }
        paths.push(p.to_string_lossy().into_owned());
    }
    for _ in 0..3 {
        let mut args: Vec<&str> = paths.iter().map(String::as_str).collect();
        args.extend(["--merge", "--plain"]);
        let (code, out, err) = run(&args);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out.lines().count(), 12 * 20_000);
    }
}

#[test]
fn sessions_list_resume_and_reopen_files_in_plain_mode() {
    let dir = std::env::temp_dir().join(format!("hem-cli-sessions-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("store");
    let with_store = |args: &[&str]| {
        let out = hem()
            .args(args)
            .env("NO_COLOR", "1")
            .env("HEM_SESSION_DIR", &store)
            .output()
            .expect("run hem");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, out, _) = with_store(&["sessions"]);
    assert_eq!(code, 0);
    assert!(out.contains("no saved sessions"), "{out}");
    let (code, _, err) = with_store(&["--resume", "--plain"]);
    assert_eq!(code, 1);
    assert!(err.contains("no session to resume"), "{err}");

    // A session file as the TUI writes it; plain mode reopens its files.
    let log = testdata("sample-plain.log");
    let gone = dir.join("rotated-away.log");
    std::fs::create_dir_all(&store).unwrap();
    let toml = format!(
        "version = 1\nsaved = \"2026-10-15 09:00:00\"\nmerge = false\nactive = \"\"\n\n\
         [[files]]\npath = {:?}\n\n[[files]]\npath = {:?}\n",
        log.to_string_lossy(),
        gone.to_string_lossy()
    );
    std::fs::write(store.join("inc.toml"), toml).unwrap();
    let (code, out, _) = with_store(&["sessions"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("inc") && out.contains("sample-plain.log"),
        "{out}"
    );
    let (code, out, err) = with_store(&["--session", "inc", "--level", "error", "--plain"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.lines().count(), 10, "{out}");
    assert!(err.contains("missing, skipped"), "{err}");

    let (code, _, err) = with_store(&["--session", "../x", "--plain"]);
    assert_eq!(code, 1);
    assert!(err.contains("bad session name"), "{err}");
    let (code, out, _) = with_store(&["sessions", "--delete", "inc"]);
    assert_eq!(code, 0);
    assert!(out.contains("deleted"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run hem until it exits, failing (instead of hanging the test run) if it
/// takes longer than `secs`.
fn run_with_timeout(args: &[&str], secs: u64) -> (i32, String, String) {
    let mut child = hem()
        .args(args)
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("hem {args:?} did not exit within {secs}s");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Start `hem ARGS -f --plain`, let it settle, run `act`, then stop it and
/// return what it printed.
fn follow(args: &[&str], act: impl FnOnce()) -> (String, String) {
    let mut child = hem()
        .args(args)
        .args(["-f", "--plain"])
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    act();
    std::thread::sleep(std::time::Duration::from_millis(2000));
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn multibyte_text_in_a_syslog_source_does_not_crash() {
    // Bytes 3 and 9 of the last line are ' ' and ':' and byte 15 is inside
    // 'é': the syslog field parser used to slice there, panic on the view
    // thread and leave plain mode waiting forever.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("sys.log");
    let mut text = String::new();
    for i in 1..=3 {
        text.push_str(&format!("Oct 13 10:02:1{i} web01 sshd[1234]: ok {i}\n"));
    }
    text.push_str("Oct 13 10:0000é host app: msg\n");
    std::fs::write(&p, text).unwrap();
    let (code, out, err) = run_with_timeout(&[p.to_str().unwrap(), "--field", "app=sshd"], 20);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.lines().count(), 3, "{out}");
}

#[test]
fn collapsed_counts_are_final_in_plain_mode() {
    // Runs longer than a view chunk (32 768 rows) used to be printed before
    // the next chunk added to their count.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("runs.log");
    let mut text = String::new();
    for word in ["alpha", "beta", "gamma"] {
        for i in 0..40_000 {
            text.push_str(&format!("{word} request {i} handled\n"));
        }
    }
    std::fs::write(&p, text).unwrap();
    let (code, out, err) = run_with_timeout(&[p.to_str().unwrap(), "--collapse"], 60);
    assert_eq!(code, 0, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        [
            "×40000 alpha request 0 handled",
            "×40000 beta request 0 handled",
            "×40000 gamma request 0 handled"
        ]
    );
}

#[test]
fn corrupt_gzip_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("bad.log.gz");
    std::fs::write(&p, b"this is not gzip").unwrap();
    let (code, _, err) = run_with_timeout(&[p.to_str().unwrap()], 20);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("gunzip"), "{err}");
}

#[test]
fn follow_prints_every_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.log");
    let b = dir.path().join("b.log");
    std::fs::write(&a, "a one\n").unwrap();
    std::fs::write(&b, "b one\n").unwrap();
    let (out, err) = follow(&[a.to_str().unwrap(), b.to_str().unwrap()], || {
        let mut f = std::fs::OpenOptions::new().append(true).open(&b).unwrap();
        f.write_all(b"b two\n").unwrap();
    });
    assert!(out.contains("==> a.log <==\na one\n"), "{out}\n{err}");
    assert!(
        out.contains("==> b.log <==\nb one\nb two\n"),
        "{out}\n{err}"
    );
}

#[test]
fn follow_after_truncation_prints_the_new_content() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("app.log");
    std::fs::write(&p, "a1\na2\na3\na4\na5\n").unwrap();
    // Truncated and refilled past its old length before hem's next poll.
    let (out, err) = follow(&[p.to_str().unwrap()], || {
        std::fs::write(&p, "b1\nb2\nb3\nb4\nb5\nb6\nb7\n").unwrap();
    });
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        ["a1", "a2", "a3", "a4", "a5", "b1", "b2", "b3", "b4", "b5", "b6", "b7"],
        "{err}"
    );
    assert!(err.contains("truncated"), "{err}");
}

#[test]
fn follow_counts_repeats_that_arrive_later() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("app.log");
    std::fs::write(&p, "same 1\n").unwrap();
    let (out, err) = follow(&[p.to_str().unwrap(), "--collapse"], || {
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"same 2\nsame 3\nother\n").unwrap();
    });
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines, ["same 1", "×2 same 1", "other"], "{err}");
}

#[cfg(unix)]
#[test]
fn follow_keeps_the_old_files_last_lines_on_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("app.log");
    std::fs::write(&p, "a1\na2\n").unwrap();
    let (out, err) = follow(&[p.to_str().unwrap()], || {
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"a3\n").unwrap();
        std::fs::rename(&p, dir.path().join("app.log.1")).unwrap();
        std::fs::write(&p, "n1\n").unwrap();
    });
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines, ["a1", "a2", "a3", "n1"], "{err}");
}

#[test]
fn half_written_lines_are_not_taken_for_whole_ones() {
    // A writer that is midway through a line when hem reads: the first half
    // used to be published as a whole line, filtered out (the match is in
    // the second half) and never looked at again.
    let mut child = hem()
        .args(["--filter", "timeout", "--plain"])
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().unwrap();
    for i in 0..3 {
        stdin
            .write_all(format!("request {i} failed with a ").as_bytes())
            .unwrap();
        stdin.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
        stdin.write_all(b"timeout\n").unwrap();
        stdin.flush().unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.lines().count(), 3, "{text}");
}

#[test]
fn a_last_line_without_newline_is_printed() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("app.log");
    std::fs::write(&p, "a\nb\nno newline at the end").unwrap();
    let (code, out, err) = run_with_timeout(&[p.to_str().unwrap()], 20);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "a\nb\nno newline at the end\n");
    let (out, err) = follow(&[p.to_str().unwrap()], || {});
    assert_eq!(out, "a\nb\nno newline at the end\n", "{err}");
}

/// Run hem with a temp dir of its own, so that leftovers can be counted.
fn hem_with_temp(dir: &std::path::Path) -> Command {
    let mut c = hem();
    c.env("NO_COLOR", "1")
        .env("TMPDIR", dir)
        .env("TMP", dir)
        .env("TEMP", dir);
    c
}

fn entries(dir: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect()
}

#[test]
fn no_temp_files_are_left_behind() {
    use std::io::{BufRead, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let gz = dir.path().join("big.log.gz");
    let f = std::fs::File::create(&gz).unwrap();
    let mut enc = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
    for i in 0..400_000 {
        writeln!(enc, "2026-10-13 10:00:00 INFO line number {i}").unwrap();
    }
    enc.finish().unwrap();
    // `hem big.log.gz | head -1`
    let mut child = hem_with_temp(&tmp)
        .args([gz.to_str().unwrap(), "--plain"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert!(first.contains("line number 0"), "{first}");
    assert!(child.wait().unwrap().success());
    assert_eq!(entries(&tmp), Vec::<PathBuf>::new(), "after | head");
    // Read to the end.
    let out = hem_with_temp(&tmp)
        .args([gz.to_str().unwrap(), "--plain"])
        .output()
        .unwrap();
    assert_eq!(out.stdout.iter().filter(|&&b| b == b'\n').count(), 400_000);
    assert_eq!(entries(&tmp), Vec::<PathBuf>::new(), "after a full read");
    // Killed while stdin is still open.
    let mut child = hem_with_temp(&tmp)
        .args(["--plain", "-f"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"INFO hello\n").unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim_end(), "INFO hello");
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(entries(&tmp), Vec::<PathBuf>::new(), "after a kill");
}

/// `hem <(command)` passes a pipe by path.
#[cfg(unix)]
#[test]
fn a_named_pipe_is_read_to_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("fifo");
    assert!(Command::new("mkfifo").arg(&p).status().unwrap().success());
    let path = p.clone();
    let writer = std::thread::spawn(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        for i in 0..1000 {
            writeln!(f, "INFO line {i}").unwrap();
        }
    });
    let (code, out, err) = run(&[p.to_str().unwrap(), "--plain"]);
    writer.join().unwrap();
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.lines().count(), 1000, "{out}");
}

/// A program that locks its log makes reads fail on Windows.
#[cfg(windows)]
#[test]
fn a_locked_file_is_an_error_not_a_hang() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("locked.log");
    std::fs::write(&p, "INFO one\nINFO two\n").unwrap();
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p)
        .unwrap();
    holder.lock().unwrap();
    for args in [
        vec![p.to_str().unwrap(), "--plain"],
        vec!["templates", p.to_str().unwrap()],
    ] {
        let mut child = hem()
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > std::time::Duration::from_secs(10) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("hem {args:?} hangs");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(err.contains("locked.log: read:"), "{args:?}: {err}");
    }
}

#[test]
fn templates_reports_a_damaged_gzip() {
    let dir = tempfile::tempdir().unwrap();
    let gz = dir.path().join("cut.log.gz");
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    for i in 0..5000 {
        writeln!(enc, "INFO request {i} took {}ms", i * 7 % 1000).unwrap();
    }
    let bytes = enc.finish().unwrap();
    std::fs::write(&gz, &bytes[..bytes.len() / 2]).unwrap();
    let (code, out, err) = run(&["templates", gz.to_str().unwrap()]);
    assert!(
        out.contains("request"),
        "what could be read is shown: {out}"
    );
    assert!(err.contains("cut.log.gz: gunzip:"), "{err}");
    assert_eq!(code, 1);
}

#[test]
fn templates_takes_custom_formats() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    std::fs::write(
        &cfg,
        "[formats.pipes]\nbase = \"plain\"\nlevel_regex = '\\|(\\w+)\\|'\n",
    )
    .unwrap();
    let log = dir.path().join("a.log");
    std::fs::write(&log, "x |error| disk full\nx |error| disk full\n").unwrap();
    let (code, out, err) = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "templates",
        log.to_str().unwrap(),
        "--format",
        "pipes",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("ERROR"), "{out}");
    let (code, _, err) = run(&["templates", log.to_str().unwrap(), "--format", "nope"]);
    assert_eq!(code, 1);
    assert!(err.contains("nope"), "{err}");
}

#[test]
fn piped_lines_are_printed_as_they_arrive() {
    use std::io::{BufRead, BufReader};
    for args in [vec!["--plain"], vec!["--plain", "-f", "--level", "info"]] {
        let mut child = hem()
            .args(&args)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for l in out.lines().map_while(Result::ok) {
                let _ = tx.send(l);
            }
        });
        for i in 0..3 {
            writeln!(stdin, "INFO line {i}").unwrap();
            stdin.flush().unwrap();
            // stdin stays open: the line must come out all the same.
            let got = rx.recv_timeout(std::time::Duration::from_secs(10));
            if got.is_err() {
                child.kill().unwrap();
            }
            assert_eq!(got, Ok(format!("INFO line {i}")), "{args:?}");
        }
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
}

/// Run hem with `TZ` set, so that `local` means the same everywhere.
fn run_in_zone(tz: &str, args: &[&str]) -> (i32, String, String) {
    let out = hem()
        .args(args)
        .env("NO_COLOR", "1")
        .env("TZ", tz)
        .output()
        .expect("run hem");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// US Eastern time, spelled out so that no zone database is needed.
const EASTERN: &str = "EST5EDT,M3.2.0,M11.1.0";

#[test]
fn tz_local_reads_times_without_a_zone_as_local() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("a.log");
    std::fs::write(
        &log,
        "2026-01-15 12:00:00 INFO winter\n\
         2026-07-15 12:00:00 INFO summer\n\
         2026-07-15T12:00:00Z INFO zulu\n",
    )
    .unwrap();
    let log = log.to_str().unwrap();
    let shown = |more: &[&str]| {
        let mut args = vec![log, "--plain"];
        args.extend(more);
        let (code, out, err) = run_in_zone(EASTERN, &args);
        assert_eq!(code, 0, "{err}");
        out.lines()
            .map(|l| l.rsplit(' ').next().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    // Noon was 17:00Z in January and 16:00Z in July.
    let jan = ["--since", "2026-01-15T16:59:00Z"];
    assert_eq!(
        shown(
            &[
                &jan[..],
                &["--until", "2026-01-15T17:01:00Z"],
                &["--tz", "local"]
            ]
            .concat()
        ),
        ["winter"]
    );
    let jul = ["--since", "2026-07-15T15:59:00Z"];
    assert_eq!(shown(&[&jul[..], &["--tz", "local"]].concat()), ["summer"]);
    // A typed time without a zone is a local one too.
    assert_eq!(
        shown(&["--since", "2026-07-15 11:59", "--tz", "local"]),
        ["summer"]
    );
    // UTC stays the default, whatever the computer's zone.
    assert!(shown(&jul).is_empty());
    assert_eq!(shown(&["--since", "2026-07-15 11:59"]), ["summer", "zulu"]);
}

#[test]
fn a_relative_time_fits_a_log_in_another_zone() {
    use hem_core::timestamp::{format_ms, TsDisplay};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("a.log");
    // Clocks at UTC-5: five minutes and two hours ago.
    let at = |ago_min: i64| format_ms(now - (300 + ago_min) * 60_000, TsDisplay::Iso, None);
    std::fs::write(&log, format!("{} old\n{} new\n", at(120), at(5))).unwrap();
    let log = log.to_str().unwrap();
    let (_, out, err) = run(&[log, "--plain", "--since", "15m", "--tz", "-05:00"]);
    assert!(out.contains("new") && !out.contains("old"), "{out}{err}");
    let (_, out, _) = run(&[log, "--plain", "--since", "15m"]);
    assert_eq!(out, "", "read as UTC, both are hours ago");
}

#[test]
fn tz_puts_merged_logs_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path().join("here.log");
    let there = dir.path().join("there.log");
    std::fs::write(
        &here,
        "2026-10-13 12:00:00 one\n2026-10-13 13:00:00 three\n",
    )
    .unwrap();
    std::fs::write(&there, "2026-10-13T10:30:00Z two\n").unwrap();
    let files = [here.to_str().unwrap(), there.to_str().unwrap()];
    let order = |more: &[&str]| {
        let (code, out, err) = run(&[&files[..], &["--merge", "--plain"], more].concat());
        assert_eq!(code, 0, "{err}");
        out.lines()
            .map(|l| l.rsplit(' ').next().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&["--tz", "+02:00"]), ["one", "two", "three"]);
    assert_eq!(order(&[]), ["two", "one", "three"]);
}

#[test]
fn tz_comes_from_the_flag_then_the_session_then_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("a.log");
    std::fs::write(&log, "2026-10-13 12:00:00 x\n").unwrap();
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, "[defaults]\ntimezone = \"+02:00\"\n").unwrap();
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        store.join("inc.toml"),
        format!(
            "version = 1\ntimezone = \"+03:00\"\n\n[[files]]\npath = {:?}\n",
            log.to_string_lossy()
        ),
    )
    .unwrap();
    // Is the line's time the same as this instant?
    let reads_as = |instant: &str, more: &[&str]| {
        let out = hem()
            .args([log.to_str().unwrap(), "--plain", "--config"])
            .arg(&cfg)
            .args(["--since", instant, "--until", instant])
            .args(more)
            .env("HEM_SESSION_DIR", &store)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        !out.stdout.is_empty()
    };
    assert!(reads_as("2026-10-13T10:00:00Z", &[]));
    assert!(reads_as("2026-10-13T09:00:00Z", &["--session", "inc"]));
    assert!(reads_as(
        "2026-10-13T12:00:00Z",
        &["--session", "inc", "--tz", "utc"]
    ));

    let (code, _, err) = run(&[log.to_str().unwrap(), "--plain", "--tz", "Mars"]);
    assert_eq!(code, 2, "a usage error");
    assert!(err.contains("Mars") && err.contains("+02:00"), "{err}");
}
