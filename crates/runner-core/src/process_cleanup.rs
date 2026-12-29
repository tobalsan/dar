use std::fmt;
use std::io;
use std::time::Duration;

pub(crate) const RUN_MARKER: &str = "DAR_RUN_MARKER";

#[derive(Debug, Default)]
pub struct CleanupReport {
    pub matched: usize,
    pub exited_after_term: usize,
    pub killed: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Each failed check, on every pass.
    pub skips: Vec<CleanupSkip>,
    /// The processes that are still there after the last pass.
    pub left_over: Vec<CleanupLeftOver>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupPhase {
    Term,
    Wait,
    Kill,
}

impl fmt::Display for CleanupPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Term => "TERM",
            Self::Wait => "wait",
            Self::Kill => "KILL",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupSkip {
    pub pass: u32,
    pub phase: CleanupPhase,
    pub pid: i32,
    pub name: String,
    pub reason: SkipReason,
}

impl fmt::Display for CleanupSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            pass,
            phase,
            pid,
            name,
            reason,
        } = self;
        write!(
            f,
            "pass={pass} phase={phase} pid={pid} name={name:?} reason={reason}"
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupLeftOver {
    pub pid: i32,
    pub name: String,
    pub reason: LeftOverReason,
}

impl fmt::Display for CleanupLeftOver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { pid, name, reason } = self;
        write!(f, "pid={pid} name={name:?} reason={reason}")
    }
}

/// A failed system call, without any data that it read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsError {
    pub errno: Option<i32>,
    pub kind: io::ErrorKind,
}

impl From<&io::Error> for OsError {
    fn from(error: &io::Error) -> Self {
        Self {
            errno: error.raw_os_error(),
            kind: error.kind(),
        }
    }
}

impl fmt::Display for OsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.errno {
            Some(errno) => write!(f, "errno={errno}"),
            None => write!(f, "kind={:?}", self.kind),
        }
    }
}

/// Why a check did not permit a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    IdentityRead(OsError),
    IdentityChanged,
    MarkerRead(OsError),
    /// The buffer of the process arguments is truncated or malformed (macOS).
    MarkerMalformed,
    MarkerAbsent,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdentityRead(error) => write!(f, "identity read error ({error})"),
            Self::IdentityChanged => f.write_str("identity changed"),
            Self::MarkerRead(error) => write!(f, "marker read error ({error})"),
            Self::MarkerMalformed => f.write_str("marker buffer truncated or malformed"),
            Self::MarkerAbsent => f.write_str("marker absent"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftOverReason {
    Skipped(SkipReason),
    SignalFailed(OsError),
    AliveAfterKill,
}

impl fmt::Display for LeftOverReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Skipped(reason) => reason.fmt(f),
            Self::SignalFailed(error) => write!(f, "signal failed ({error})"),
            Self::AliveAfterKill => f.write_str("alive after SIGKILL"),
        }
    }
}

/// Stop same-user processes that inherited this exact run marker. It repeats
/// the scan and stop sequence, at most 3 times. `grace` is the grace period of
/// the first pass. This blocks for about 10 seconds at most.
pub fn cleanup_marked_processes(marker: &str, grace: Duration) -> CleanupReport {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return supported::cleanup(marker, grace);

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (marker, grace);
        CleanupReport::default()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod supported {
    use super::*;
    use std::time::Instant;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) struct Identity {
        pub(super) uid: libc::uid_t,
        pub(super) start: (u64, u64),
    }

    fn gone(error: &io::Error) -> bool {
        matches!(error.raw_os_error(), Some(libc::ESRCH | libc::ENOENT))
    }

    /// What one identity read returns. The name is not part of the identity,
    /// because an `exec` changes it.
    pub(super) struct Observed {
        pub(super) identity: Identity,
        pub(super) name: String,
    }

    fn matches_marker(env: &[u8], entry: &[u8]) -> bool {
        env.split_inclusive(|&byte| byte == 0)
            .any(|value| value.strip_suffix(&[0]) == Some(entry))
    }

    /// The operating system calls the cleanup needs. Unit tests fake them.
    pub(super) trait ProcessTable {
        fn pids(&mut self) -> io::Result<Vec<libc::pid_t>>;
        /// `None` means that the process is gone.
        fn identity(&mut self, pid: libc::pid_t) -> io::Result<Option<Observed>>;
        /// `Ok` means that the process carries the marker.
        fn marker(&mut self, pid: libc::pid_t, entry: &[u8]) -> Result<(), SkipReason>;
        fn signal(&mut self, pid: libc::pid_t, signal: libc::c_int) -> io::Result<()>;
    }

    struct System;

    impl ProcessTable for System {
        fn pids(&mut self) -> io::Result<Vec<libc::pid_t>> {
            platform::pids()
        }

        fn identity(&mut self, pid: libc::pid_t) -> io::Result<Option<Observed>> {
            platform::identity(pid)
        }

        fn marker(&mut self, pid: libc::pid_t, entry: &[u8]) -> Result<(), SkipReason> {
            platform::marker(pid, entry)
        }

        fn signal(&mut self, pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
            if unsafe { libc::kill(pid, signal) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    const MAX_PASSES: u32 = 3;

    pub(super) struct Limits {
        /// The grace period of pass 1.
        pub(super) grace: Duration,
        /// The grace period of each later pass.
        pub(super) retry_grace: Duration,
        /// Starts with the first scan. No pass starts after it.
        pub(super) deadline: Duration,
        /// Between a pass that left processes and the next check.
        pub(super) pause: Duration,
    }

    impl Limits {
        pub(super) fn new(grace: Duration) -> Self {
            Self {
                grace,
                retry_grace: grace.min(Duration::from_secs(2)),
                deadline: Duration::from_secs(10),
                pause: Duration::from_millis(150),
            }
        }
    }

    /// One matched process, followed by pid plus identity across passes.
    struct Tracked {
        pid: libc::pid_t,
        identity: Identity,
        /// The last known command name.
        name: String,
        /// The last known result, for the left-over record.
        last: LeftOverReason,
        gone: bool,
        /// Its identity changed, so the next pass does not carry it.
        changed: bool,
        killed: bool,
        signal_failed: bool,
    }

    impl Tracked {
        fn carried(&self) -> bool {
            !self.gone && !self.changed
        }

        fn rename(&mut self, name: String) {
            if !name.is_empty() {
                self.name = name;
            }
        }

        /// Read the identity again. `None` means that it still matches, or
        /// that the process is gone.
        fn check_identity(&mut self, table: &mut impl ProcessTable) -> Option<SkipReason> {
            match table.identity(self.pid) {
                Ok(None) => self.gone = true,
                Ok(Some(current)) if current.identity == self.identity => self.rename(current.name),
                Ok(Some(_)) => {
                    self.changed = true;
                    return Some(SkipReason::IdentityChanged);
                }
                Err(error) => return Some(SkipReason::IdentityRead(OsError::from(&error))),
            }
            None
        }

        fn skip(
            &mut self,
            report: &mut CleanupReport,
            pass: u32,
            phase: CleanupPhase,
            reason: SkipReason,
        ) {
            self.last = LeftOverReason::Skipped(reason);
            report.skips.push(CleanupSkip {
                pass,
                phase,
                pid: self.pid,
                name: self.name.clone(),
                reason,
            });
        }
    }

    /// Check the process again and signal it only if every check passes.
    fn signal_verified(
        table: &mut impl ProcessTable,
        process: &mut Tracked,
        entry: &[u8],
        signal: libc::c_int,
        report: &mut CleanupReport,
        pass: u32,
    ) -> bool {
        // Identity, marker, identity again, then signal.
        let mut failure = process.check_identity(table);
        if failure.is_none() && !process.gone {
            let marker = table.marker(process.pid, entry);
            failure = process.check_identity(table).or(marker.err());
        }
        if process.gone {
            return false;
        }
        if let Some(reason) = failure {
            let phase = if signal == libc::SIGKILL {
                CleanupPhase::Kill
            } else {
                CleanupPhase::Term
            };
            process.skip(report, pass, phase, reason);
            return false;
        }
        // Both checks must precede every signal. PID reuse remains
        // possible in the window between the final check and kill.
        match table.signal(process.pid, signal) {
            Ok(()) => {
                process.signal_failed = false;
                process.killed |= signal == libc::SIGKILL;
                process.last = LeftOverReason::AliveAfterKill;
                return true;
            }
            Err(error) if gone(&error) => process.gone = true,
            Err(error) => {
                process.signal_failed = true;
                process.last = LeftOverReason::SignalFailed(OsError::from(&error));
            }
        }
        false
    }

    fn pause(limits: &Limits, deadline: Instant) {
        let left = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(limits.pause.min(left));
    }

    /// The processes that this scan matches.
    fn scan(
        table: &mut impl ProcessTable,
        pids: Vec<libc::pid_t>,
        entry: &[u8],
    ) -> Vec<(libc::pid_t, Observed)> {
        let uid = unsafe { libc::geteuid() };
        let own_pid = unsafe { libc::getpid() };
        pids.into_iter()
            .filter(|&pid| pid > 0 && pid != own_pid)
            .filter_map(|pid| {
                let observed = table.identity(pid).ok()??;
                (observed.identity.uid == uid && table.marker(pid, entry).is_ok())
                    .then_some((pid, observed))
            })
            .collect()
    }

    /// TERM the work, wait up to `grace`, then KILL what is left.
    fn stop(
        table: &mut impl ProcessTable,
        work: Vec<&mut Tracked>,
        entry: &[u8],
        grace: Duration,
        deadline: Instant,
        report: &mut CleanupReport,
        pass: u32,
    ) {
        let mut pending = Vec::new();
        for process in work {
            if signal_verified(table, process, entry, libc::SIGTERM, report, pass) {
                pending.push(process);
            }
        }

        let term_sent_at = Instant::now();
        // Slow checks can use up time, so cut the grace again.
        let grace = grace.min(deadline.saturating_duration_since(term_sent_at));
        while !pending.is_empty() {
            pending.retain_mut(|process| {
                // A read error keeps the process pending. The KILL check decides.
                if let Some(reason @ SkipReason::IdentityChanged) = process.check_identity(table) {
                    process.skip(report, pass, CleanupPhase::Wait, reason);
                }
                process.carried()
            });
            let remaining = grace.saturating_sub(term_sent_at.elapsed());
            if pending.is_empty() || remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
        for process in pending {
            signal_verified(table, process, entry, libc::SIGKILL, report, pass);
        }
    }

    pub(super) fn cleanup(marker: &str, grace: Duration) -> CleanupReport {
        run(&mut System, marker, &Limits::new(grace))
    }

    pub(super) fn run(
        table: &mut impl ProcessTable,
        marker: &str,
        limits: &Limits,
    ) -> CleanupReport {
        let mut report = CleanupReport::default();
        if marker.is_empty() {
            return report;
        }
        let entry = format!("{RUN_MARKER}={marker}");
        let entry = entry.as_bytes();
        let mut tracked: Vec<Tracked> = Vec::new();
        let mut deadline = None;
        for pass in 1..=MAX_PASSES {
            let carried = tracked.iter().any(Tracked::carried);
            if let Some(deadline) = deadline {
                if carried {
                    pause(limits, deadline);
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            let deadline = *deadline.get_or_insert_with(|| Instant::now() + limits.deadline);
            let Ok(pids) = table.pids() else {
                report.failed += 1;
                break;
            };
            let mut matched = Vec::new();
            for (pid, Observed { identity, name }) in scan(table, pids, entry) {
                matched.push((pid, identity));
                match tracked
                    .iter_mut()
                    .find(|t| t.pid == pid && t.identity == identity)
                {
                    Some(known) => known.rename(name),
                    None => tracked.push(Tracked {
                        pid,
                        identity,
                        name,
                        last: LeftOverReason::AliveAfterKill,
                        gone: false,
                        changed: false,
                        killed: false,
                        signal_failed: false,
                    }),
                }
            }
            // A carried process is work even if this scan could not read it.
            let work: Vec<_> = tracked
                .iter_mut()
                .filter(|t| t.carried() || matched.contains(&(t.pid, t.identity)))
                .collect();
            if work.is_empty() {
                break;
            }
            let grace = if pass == 1 {
                limits.grace
            } else {
                limits.retry_grace
            };
            stop(table, work, entry, grace, deadline, &mut report, pass);
        }

        // A process that just got SIGKILL needs a moment to disappear.
        if let Some(deadline) = deadline {
            if tracked.iter().any(Tracked::carried) {
                pause(limits, deadline);
            }
        }
        // Left over: the same process is still there, or Dar cannot read it.
        for process in tracked.iter_mut().filter(|t| !t.gone) {
            let left = match table.identity(process.pid) {
                Ok(None) => {
                    process.gone = true;
                    false
                }
                Ok(Some(current)) => {
                    let same = current.identity.start == process.identity.start;
                    if same {
                        process.rename(current.name);
                    }
                    same
                }
                Err(_) => true,
            };
            if left {
                report.left_over.push(CleanupLeftOver {
                    pid: process.pid,
                    name: process.name.clone(),
                    reason: process.last,
                });
            }
        }

        report.matched = tracked.len();
        for process in &tracked {
            let count = if process.killed {
                &mut report.killed
            } else if process.gone {
                &mut report.exited_after_term
            } else if process.signal_failed {
                &mut report.failed
            } else {
                &mut report.skipped
            };
            *count += 1;
        }
        report
    }

    #[cfg(target_os = "linux")]
    mod platform {
        use super::*;
        use std::fs;

        pub(super) fn pids() -> io::Result<Vec<libc::pid_t>> {
            Ok(fs::read_dir("/proc")?
                .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
                .collect())
        }

        pub(super) fn identity(pid: libc::pid_t) -> io::Result<Option<Observed>> {
            match read_identity(pid) {
                Err(error) if gone(&error) => Ok(None),
                result => result,
            }
        }

        fn read_identity(pid: libc::pid_t) -> io::Result<Option<Observed>> {
            let stat = fs::read(format!("/proc/{pid}/stat"))?;
            // comm can contain spaces, closing parentheses, and non-UTF-8 bytes.
            let invalid = || io::Error::from(io::ErrorKind::InvalidData);
            let end = stat.iter().rposition(|&b| b == b')').ok_or_else(invalid)?;
            let start_of_name = stat.iter().position(|&b| b == b'(').ok_or_else(invalid)?;
            let name = stat.get(start_of_name + 1..end).ok_or_else(invalid)?;
            let name = String::from_utf8_lossy(name).into_owned();
            let fields = std::str::from_utf8(&stat[end + 1..]).map_err(|_| invalid())?;
            let mut fields = fields.split_ascii_whitespace();
            if matches!(fields.next(), Some("Z" | "X" | "x")) {
                return Ok(None);
            }
            let start = fields
                .nth(18)
                .and_then(|field| field.parse().ok())
                .ok_or_else(invalid)?;
            let status = fs::read(format!("/proc/{pid}/status"))?;
            let uid = status
                .split(|&b| b == b'\n')
                .find_map(|line| line.strip_prefix(b"Uid:"))
                .and_then(|ids| std::str::from_utf8(ids).ok())
                .and_then(|ids| ids.split_ascii_whitespace().nth(1))
                .and_then(|uid| uid.parse().ok())
                .ok_or_else(invalid)?;
            Ok(Some(Observed {
                identity: Identity {
                    uid,
                    start: (start, 0),
                },
                name,
            }))
        }

        pub(super) fn marker(pid: libc::pid_t, entry: &[u8]) -> Result<(), SkipReason> {
            let env = fs::read(format!("/proc/{pid}/environ"))
                .map_err(|error| SkipReason::MarkerRead(OsError::from(&error)))?;
            matches_marker(&env, entry)
                .then_some(())
                .ok_or(SkipReason::MarkerAbsent)
        }
    }

    #[cfg(target_os = "macos")]
    mod platform {
        use super::*;
        use std::{mem, ptr};

        pub(super) fn pids() -> io::Result<Vec<libc::pid_t>> {
            let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
            if count <= 0 {
                return Err(io::Error::last_os_error());
            }
            let mut pids = vec![0; count as usize + 32];
            loop {
                let bytes = mem::size_of_val(pids.as_slice()) as libc::c_int;
                let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
                if count <= 0 {
                    return Err(io::Error::last_os_error());
                }
                if (count as usize) < pids.len() {
                    pids.truncate(count as usize);
                    return Ok(pids);
                }
                pids.resize(pids.len() * 2, 0);
            }
        }

        pub(super) fn identity(pid: libc::pid_t) -> io::Result<Option<Observed>> {
            let mut info = mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
            let size = mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            if read != size {
                let error = io::Error::last_os_error();
                return if gone(&error) { Ok(None) } else { Err(error) };
            }
            let info = unsafe { info.assume_init() };
            if info.pbi_status == libc::SZOMB {
                return Ok(None);
            }
            let name: Vec<u8> = info
                .pbi_comm
                .iter()
                .map(|&byte| byte as u8)
                .take_while(|&byte| byte != 0)
                .collect();
            Ok(Some(Observed {
                identity: Identity {
                    uid: info.pbi_uid,
                    start: (info.pbi_start_tvsec, info.pbi_start_tvusec),
                },
                name: String::from_utf8_lossy(&name).into_owned(),
            }))
        }

        const PROCARGS_ATTEMPTS: usize = 10;

        pub(super) fn marker(pid: libc::pid_t, entry: &[u8]) -> Result<(), SkipReason> {
            let failed = || SkipReason::MarkerRead(OsError::from(&io::Error::last_os_error()));
            let max_size = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
            if max_size <= 0 {
                return Err(failed());
            }
            let mut bytes = vec![0u8; max_size as usize + mem::size_of::<libc::c_int>()];
            let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
            let mut size = bytes.len();
            let mut status = -1;
            // The kernel sometimes fails this read with EIO for a live process.
            // Without a retry, a marked process looks unmarked and survives.
            for _ in 0..PROCARGS_ATTEMPTS {
                size = bytes.len();
                status = unsafe {
                    libc::sysctl(
                        mib.as_mut_ptr(),
                        3,
                        bytes.as_mut_ptr().cast(),
                        &mut size,
                        ptr::null_mut(),
                        0,
                    )
                };
                if status == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EIO) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if status != 0 {
                return Err(failed());
            }
            // The kernel can truncate to the supplied capacity and omit the
            // beginning of the buffer. Its layout is ambiguous in that case.
            let env = (size < bytes.len())
                .then(|| bytes.get(..size).and_then(environment))
                .flatten()
                .ok_or(SkipReason::MarkerMalformed)?;
            matches_marker(env, entry)
                .then_some(())
                .ok_or(SkipReason::MarkerAbsent)
        }

        fn environment(bytes: &[u8]) -> Option<&[u8]> {
            // argc, executable path, padding, argc argv entries, env entries.
            let (argc, bytes) = bytes.split_at_checked(mem::size_of::<libc::c_int>())?;
            let argc = libc::c_int::from_ne_bytes(argc.try_into().ok()?);
            if argc <= 0 {
                return None;
            }
            let path_end = bytes.iter().position(|&b| b == 0)?;
            let args_start = bytes[path_end..].iter().position(|&b| b != 0)?;
            let mut rest = &bytes[path_end + args_start..];
            for _ in 0..argc {
                let end = rest.iter().position(|&b| b == 0)?;
                rest = &rest[end + 1..];
            }
            Some(rest)
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
