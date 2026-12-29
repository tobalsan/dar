use super::supported::{run, Identity, Limits, Observed, ProcessTable};
use super::{
    CleanupLeftOver, CleanupPhase, CleanupReport, CleanupSkip, LeftOverReason, OsError, SkipReason,
};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::time::{Duration, Instant};

const MARKER: &str = "invented-run";
const LIMITS: Limits = Limits {
    grace: ms(20),
    retry_grace: ms(20),
    deadline: ms(5_000),
    pause: ms(10),
};

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[derive(Clone, Copy)]
enum Id {
    Same,
    /// The pid now has another start time.
    Changed,
    /// The same process now has another user.
    OtherUser,
    Error,
}

/// One marked process. Its identity and marker reads follow `ids` and
/// `reads`, then give `id_then` and `then`.
struct Fake {
    ids: VecDeque<Id>,
    id_then: Id,
    name: &'static str,
    ignores_term: bool,
    ignores_kill: bool,
    signal_errno: Option<i32>,
    /// How long each marker read takes.
    read_time: Duration,
    reads: VecDeque<Result<(), SkipReason>>,
    then: Result<(), SkipReason>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            ids: VecDeque::new(),
            id_then: Id::Same,
            name: "server",
            ignores_term: false,
            ignores_kill: false,
            signal_errno: None,
            read_time: Duration::ZERO,
            reads: VecDeque::new(),
            then: Ok(()),
        }
    }
}

#[derive(Default)]
struct Table {
    processes: BTreeMap<i32, Fake>,
    signals: Vec<(i32, i32)>,
    scans: usize,
    failing_scan: Option<usize>,
    /// Identity reads of a process that exited give an error.
    exited_is_unreadable: bool,
    exit_seen: bool,
}

impl Table {
    fn with(mut self, pid: i32, fake: Fake) -> Self {
        self.processes.insert(pid, fake);
        self
    }
}

impl ProcessTable for Table {
    fn pids(&mut self) -> io::Result<Vec<i32>> {
        self.scans += 1;
        if self.failing_scan == Some(self.scans) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(self.processes.keys().copied().collect())
    }

    fn identity(&mut self, pid: i32) -> io::Result<Option<Observed>> {
        let Some(fake) = self.processes.get_mut(&pid) else {
            // The first read after the signal still sees the exit.
            if self.exited_is_unreadable && std::mem::replace(&mut self.exit_seen, true) {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            return Ok(None);
        };
        let mut identity = Identity {
            uid: unsafe { libc::geteuid() },
            start: (pid as u64, 0),
        };
        match fake.ids.pop_front().unwrap_or(fake.id_then) {
            Id::Same => {}
            Id::Changed => identity.start = (0, 0),
            Id::OtherUser => identity.uid += 1,
            Id::Error => return Err(io::Error::from_raw_os_error(libc::EIO)),
        }
        Ok(Some(Observed {
            identity,
            name: fake.name.into(),
        }))
    }

    fn marker(&mut self, pid: i32, _entry: &[u8]) -> Result<(), SkipReason> {
        self.processes
            .get_mut(&pid)
            .map_or(Err(SkipReason::MarkerAbsent), |fake| {
                std::thread::sleep(fake.read_time);
                fake.reads.pop_front().unwrap_or(fake.then)
            })
    }

    fn signal(&mut self, pid: i32, signal: i32) -> io::Result<()> {
        self.signals.push((pid, signal));
        let fake = &self.processes[&pid];
        if let Some(errno) = fake.signal_errno {
            return Err(io::Error::from_raw_os_error(errno));
        }
        let ignored = match signal {
            libc::SIGKILL => fake.ignores_kill,
            _ => fake.ignores_term,
        };
        if !ignored {
            self.processes.remove(&pid);
        }
        Ok(())
    }
}

#[test]
fn a_temporary_check_failure_is_retried_on_a_later_pass() {
    // The scan reads the marker, then the check before SIGTERM fails once.
    let mut table = Table::default().with(
        101,
        Fake {
            reads: [Ok(()), Err(SkipReason::MarkerAbsent)].into(),
            ..Fake::default()
        },
    );
    let report = run(&mut table, MARKER, &LIMITS);
    assert_eq!(table.signals, [(101, libc::SIGTERM)]);
    assert_eq!(report.matched, 1);
    assert_eq!(report.exited_after_term, 1);
    assert_eq!(report.skipped, 0);
}

fn eio() -> SkipReason {
    SkipReason::MarkerRead(OsError::from(&io::Error::from_raw_os_error(libc::EIO)))
}

#[test]
fn a_permanent_check_failure_is_left_over_without_a_signal() {
    // Only the first scan reads the marker, so later scans do not see it.
    let mut table = Table::default().with(
        101,
        Fake {
            reads: [Ok(())].into(),
            then: Err(eio()),
            ..Fake::default()
        },
    );
    let report = run(&mut table, MARKER, &LIMITS);
    assert_eq!(table.signals, []);
    assert_eq!(table.scans, 3);
    assert_eq!((report.matched, report.skipped), (1, 1));
    assert_eq!(
        report.left_over,
        [CleanupLeftOver {
            pid: 101,
            name: "server".into(),
            reason: LeftOverReason::Skipped(eio()),
        }]
    );
}

fn skip(pass: u32, phase: CleanupPhase, reason: SkipReason) -> CleanupSkip {
    CleanupSkip {
        pass,
        phase,
        pid: 101,
        name: "server".into(),
        reason,
    }
}

fn run_one(fake: Fake) -> (Table, CleanupReport) {
    let mut table = Table::default().with(101, fake);
    let report = run(&mut table, MARKER, &LIMITS);
    (table, report)
}

#[test]
fn a_skip_keeps_its_record_when_the_retry_succeeds() {
    for reason in [eio(), SkipReason::MarkerMalformed, SkipReason::MarkerAbsent] {
        let (_, report) = run_one(Fake {
            reads: [Ok(()), Err(reason)].into(),
            ..Fake::default()
        });
        assert_eq!(report.skips, [skip(1, CleanupPhase::Term, reason)]);
        assert_eq!((report.skipped, report.exited_after_term), (0, 1));
        assert_eq!(report.left_over, []);
    }
}

#[test]
fn an_identity_read_error_is_a_skip() {
    // The scan reads the identity once, then the check before SIGTERM fails.
    let (table, report) = run_one(Fake {
        ids: [Id::Same, Id::Error].into(),
        ..Fake::default()
    });
    let error = OsError::from(&io::Error::from_raw_os_error(libc::EIO));
    assert_eq!(
        report.skips,
        [skip(1, CleanupPhase::Term, SkipReason::IdentityRead(error))]
    );
    assert_eq!(table.signals, [(101, libc::SIGTERM)]);
}

#[test]
fn a_changed_identity_gets_no_signal_and_is_not_carried() {
    let (table, report) = run_one(Fake {
        ids: [Id::Same, Id::Changed, Id::Changed, Id::Changed].into(),
        reads: [Ok(())].into(),
        then: Err(SkipReason::MarkerAbsent),
        ..Fake::default()
    });
    assert_eq!(table.signals, []);
    assert_eq!(
        report.skips,
        [skip(1, CleanupPhase::Term, SkipReason::IdentityChanged)]
    );
    assert_eq!((report.matched, report.skipped), (1, 1));
}

#[test]
fn a_changed_identity_during_the_wait_is_a_skip() {
    let (table, report) = run_one(Fake {
        // Scan, two checks before SIGTERM, then the wait.
        ids: [Id::Same, Id::Same, Id::Same, Id::Changed, Id::Changed].into(),
        reads: [Ok(()), Ok(())].into(),
        then: Err(SkipReason::MarkerAbsent),
        ignores_term: true,
        ..Fake::default()
    });
    assert_eq!(table.signals, [(101, libc::SIGTERM)]);
    assert_eq!(
        report.skips,
        [skip(1, CleanupPhase::Wait, SkipReason::IdentityChanged)]
    );
}

#[test]
fn a_process_that_outlives_sigkill_counts_once_as_killed() {
    let (table, report) = run_one(Fake {
        ignores_term: true,
        ignores_kill: true,
        ..Fake::default()
    });
    assert_eq!(table.signals.len(), 6);
    assert_eq!((report.matched, report.killed, report.skipped), (1, 1, 0));
    assert_eq!(report.left_over[0].reason, LeftOverReason::AliveAfterKill);
}

#[test]
fn a_failed_signal_is_not_a_skip() {
    let (_, report) = run_one(Fake {
        signal_errno: Some(libc::EPERM),
        ..Fake::default()
    });
    assert_eq!(report.skips, []);
    assert_eq!((report.matched, report.failed), (1, 1));
    let error = OsError::from(&io::Error::from_raw_os_error(libc::EPERM));
    assert_eq!(
        report.left_over[0].reason,
        LeftOverReason::SignalFailed(error)
    );
}

#[test]
fn an_unmarked_process_gets_no_signal_and_no_record() {
    let (table, report) = run_one(Fake {
        then: Err(SkipReason::MarkerAbsent),
        ..Fake::default()
    });
    assert_eq!(table.signals, []);
    assert_eq!((report.matched, table.scans), (0, 1));
    assert_eq!((report.skips.len(), report.left_over.len()), (0, 0));
}

#[test]
fn a_record_escapes_the_command_name() {
    let (_, report) = run_one(Fake {
        name: "dev\nserver",
        reads: [Ok(()), Err(SkipReason::MarkerAbsent)].into(),
        ..Fake::default()
    });
    assert_eq!(
        report.skips[0].to_string(),
        r#"pass=1 phase=TERM pid=101 name="dev\nserver" reason=marker absent"#
    );
}

/// A marked process that no signal stops.
fn unstoppable() -> Fake {
    Fake {
        ignores_term: true,
        ignores_kill: true,
        ..Fake::default()
    }
}

fn timed(fake: Fake, limits: Limits) -> (Table, CleanupReport, Duration) {
    let mut table = Table::default().with(101, fake);
    let start = Instant::now();
    let report = run(&mut table, MARKER, &limits);
    (table, report, start.elapsed())
}

#[test]
fn the_deadline_cuts_the_grace_and_stops_new_passes() {
    let (table, report, elapsed) = timed(
        unstoppable(),
        Limits {
            grace: ms(2_000),
            deadline: ms(50),
            ..LIMITS
        },
    );
    assert!(elapsed < ms(1_000), "{elapsed:?}");
    assert_eq!(table.scans, 1);
    assert_eq!(report.left_over.len(), 1);
}

#[test]
fn later_passes_use_the_retry_grace() {
    let (table, _, elapsed) = timed(
        unstoppable(),
        Limits {
            grace: ms(200),
            retry_grace: ms(10),
            ..LIMITS
        },
    );
    assert_eq!(table.scans, 3);
    assert!(elapsed >= ms(200) && elapsed < ms(400), "{elapsed:?}");
}

#[test]
fn a_pass_that_leaves_a_process_pauses_before_the_next_check() {
    let fake = Fake {
        reads: [Ok(()), Err(SkipReason::MarkerAbsent)].into(),
        ..Fake::default()
    };
    let (_, _, elapsed) = timed(
        fake,
        Limits {
            pause: ms(200),
            ..LIMITS
        },
    );
    assert!(elapsed >= ms(200), "{elapsed:?}");
}

#[test]
fn a_clean_run_ends_after_one_empty_scan_with_no_pause() {
    let (table, _, elapsed) = timed(
        Fake::default(),
        Limits {
            pause: ms(2_000),
            ..LIMITS
        },
    );
    assert_eq!(table.scans, 2);
    assert!(elapsed < ms(1_000), "{elapsed:?}");
}

#[test]
fn a_failed_pid_list_counts_once_and_leaves_tracked_processes() {
    let mut table = Table {
        failing_scan: Some(2),
        ..Table::default()
    }
    .with(101, unstoppable());
    let report = run(&mut table, MARKER, &LIMITS);
    assert_eq!((report.failed, report.killed, table.scans), (1, 1, 2));
    assert_eq!(report.left_over.len(), 1);
}

#[test]
fn slow_checks_do_not_add_the_grace_to_the_deadline() {
    let fake = Fake {
        read_time: ms(150),
        ..unstoppable()
    };
    let (_, _, elapsed) = timed(
        fake,
        Limits {
            grace: ms(1_000),
            deadline: ms(400),
            ..LIMITS
        },
    );
    // Scan 150 ms, TERM check 150 ms, wait up to 100 ms, KILL check 150 ms.
    // Without the deadline bound, the wait takes 250 ms.
    assert!(elapsed < ms(640), "{elapsed:?}");
}

#[test]
fn a_process_that_is_confirmed_gone_is_never_left_over() {
    let mut table = Table {
        exited_is_unreadable: true,
        ..Table::default()
    }
    .with(101, Fake::default());
    let report = run(&mut table, MARKER, &LIMITS);
    assert_eq!(report.exited_after_term, 1);
    assert_eq!(report.left_over, []);
}

#[test]
fn an_identity_change_after_the_marker_read_prevents_the_signal() {
    // Scan, first check read, then the read that follows the marker.
    let (table, report) = run_one(Fake {
        ids: [Id::Same, Id::Same].into(),
        id_then: Id::Changed,
        reads: [Ok(()), Ok(())].into(),
        then: Err(SkipReason::MarkerAbsent),
        ..Fake::default()
    });
    assert_eq!(table.signals, []);
    assert_eq!(report.skips[0].reason, SkipReason::IdentityChanged);
}

#[test]
fn a_process_that_changed_user_is_left_over() {
    let (table, report) = run_one(Fake {
        ids: [Id::Same].into(),
        id_then: Id::OtherUser,
        ..Fake::default()
    });
    assert_eq!(table.signals, []);
    assert_eq!(
        report.left_over[0].reason,
        LeftOverReason::Skipped(SkipReason::IdentityChanged)
    );
}

#[test]
fn a_read_error_during_the_wait_leaves_the_decision_to_the_kill_check() {
    // Scan and two checks before SIGTERM, then one failed read in the wait.
    let (table, report) = run_one(Fake {
        ids: [Id::Same, Id::Same, Id::Same, Id::Error].into(),
        ignores_term: true,
        ..Fake::default()
    });
    assert_eq!(table.signals, [(101, libc::SIGTERM), (101, libc::SIGKILL)]);
    assert_eq!(report.skips, []);
}

#[test]
fn a_process_that_dar_cannot_read_at_the_end_is_left_over() {
    let (table, report) = run_one(Fake {
        ids: [Id::Same].into(),
        id_then: Id::Error,
        ..Fake::default()
    });
    assert_eq!(table.signals, []);
    assert_eq!(report.left_over.len(), 1);
}

#[test]
fn production_limits_follow_the_grace_of_the_caller() {
    let limits = Limits::new(ms(5_000));
    assert_eq!((limits.grace, limits.retry_grace), (ms(5_000), ms(2_000)));
    assert_eq!((limits.deadline, limits.pause), (ms(10_000), ms(150)));
    assert_eq!(Limits::new(ms(300)).retry_grace, ms(300));
}
