#![cfg(any(target_os = "linux", target_os = "macos"))]

use runner_core::cleanup_marked_processes;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Fixture(Child);

impl Fixture {
    fn start(marker: Option<&str>, mode: &str) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "fixture_process", "--nocapture"])
            .env("DAR_CLEANUP_FIXTURE", mode)
            .env_remove("DAR_RUN_MARKER")
            .process_group(0)
            .stdout(Stdio::piped());
        if let Some(marker) = marker {
            command.env("DAR_RUN_MARKER", marker);
        }
        let mut fixture = Self(command.spawn().unwrap());
        let output = BufReader::new(fixture.0.stdout.take().unwrap());
        assert!(output.lines().any(|line| line.unwrap() == "ready"));
        fixture
    }

    fn assert_exits(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "child survived cleanup");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn stops_only_exactly_marked_processes_with_term_then_kill() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().to_str().unwrap();
    let normal = "normal";
    let stubborn = "ignore-term";
    let mut graceful = Fixture::start(Some(marker), normal);
    let mut forced = Fixture::start(Some(marker), stubborn);
    let mut controls = [
        Fixture::start(None, normal),
        Fixture::start(Some("other attempt"), normal),
        Fixture::start(Some(&format!("{marker}-retry")), normal),
    ];

    let grace = Duration::from_millis(300);
    let start = Instant::now();
    let report = cleanup_marked_processes(marker, grace);
    assert!(start.elapsed() >= grace, "{report:?}");
    assert!(start.elapsed() < grace + Duration::from_secs(2));
    assert_eq!(report.matched, 2);
    assert_eq!(report.exited_after_term, 1);
    assert_eq!(report.killed, 1);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.failed, 0);
    graceful.assert_exits();
    forced.assert_exits();
    for control in &mut controls {
        assert!(control.0.try_wait().unwrap().is_none());
    }
}

#[test]
fn skips_a_survivor_that_execs_without_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().to_str().unwrap();
    let mut child = Fixture::start(Some(marker), "strip-marker");
    let report = cleanup_marked_processes(marker, Duration::from_secs(1));
    assert_eq!(report.matched, 1);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.killed, 0);
    assert!(child.0.try_wait().unwrap().is_none());
}

#[test]
fn stops_a_child_that_starts_after_the_first_scan() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().to_str().unwrap();
    let pid_file = dir.path().join("late-child");
    let mut parent = Fixture::start(
        Some(marker),
        &format!("spawn-on-term:{}", pid_file.display()),
    );
    let report = cleanup_marked_processes(marker, Duration::from_secs(1));
    let child: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
    let alive = unsafe { libc::kill(child, 0) } == 0;
    assert!(!alive, "late child survived: {report:?}");
    assert_eq!((report.matched, report.exited_after_term), (2, 2));
    assert_eq!(report.left_over, []);
    parent.assert_exits();
}

#[test]
fn fixture_process() {
    let Ok(mode) = std::env::var("DAR_CLEANUP_FIXTURE") else {
        return;
    };
    if mode == "ignore-term" {
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    if mode == "strip-marker" {
        await_term_after_ready();
        let error = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixture_process"])
            .env("DAR_CLEANUP_FIXTURE", "normal")
            .env_remove("DAR_RUN_MARKER")
            .stdout(Stdio::null())
            .exec();
        panic!("fixture exec failed: {error}");
    }
    if let Some(pid_file) = mode.strip_prefix("spawn-on-term:") {
        await_term_after_ready();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixture_process"])
            .env("DAR_CLEANUP_FIXTURE", "normal")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        std::fs::write(pid_file, child.id().to_string()).unwrap();
        std::process::exit(0);
    }
    println!("ready");
    std::thread::sleep(Duration::from_secs(30));
}

/// Report ready, then wait for SIGTERM.
fn await_term_after_ready() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static TERM_RECEIVED: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_term(_: libc::c_int) {
        TERM_RECEIVED.store(true, Ordering::Relaxed);
    }
    unsafe { libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t) };
    println!("ready");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !TERM_RECEIVED.load(Ordering::Relaxed) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}
