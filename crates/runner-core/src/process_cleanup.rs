use std::time::Duration;

pub(crate) const RUN_MARKER: &str = "DAR_RUN_MARKER";

#[derive(Debug, Default)]
pub struct CleanupReport {
    pub matched: usize,
    pub exited_after_term: usize,
    pub killed: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// Stop same-user processes that inherited this exact run marker. This blocks
/// for up to the grace period plus scanning and signalling time.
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
    use std::io;
    use std::time::Instant;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Identity {
        uid: libc::uid_t,
        start: (u64, u64),
    }

    fn gone(error: &io::Error) -> bool {
        matches!(error.raw_os_error(), Some(libc::ESRCH | libc::ENOENT))
    }

    fn matches_marker(env: &[u8], entry: &[u8]) -> bool {
        env.split_inclusive(|&byte| byte == 0)
            .any(|value| value.strip_suffix(&[0]) == Some(entry))
    }

    fn signal_verified(
        pid: libc::pid_t,
        identity: Identity,
        entry: &[u8],
        signal: libc::c_int,
        report: &mut CleanupReport,
    ) -> bool {
        let observed = platform::identity(pid);
        let (current, marked) = match observed {
            Ok(Some(current)) if current == identity => {
                let marked = platform::has_marker(pid, entry);
                (platform::identity(pid), marked)
            }
            observed => (observed, false),
        };
        match current {
            Ok(Some(current)) if current == identity && marked => {
                // Both checks must precede every signal. PID reuse remains
                // possible in the window between the final check and kill.
                if unsafe { libc::kill(pid, signal) } == 0 {
                    return true;
                }
                if gone(&io::Error::last_os_error()) {
                    report.exited_after_term += 1;
                } else {
                    report.failed += 1;
                }
            }
            Ok(None) => report.exited_after_term += 1,
            _ => report.skipped += 1,
        }
        false
    }

    pub(super) fn cleanup(marker: &str, grace: Duration) -> CleanupReport {
        let mut report = CleanupReport::default();
        if marker.is_empty() {
            return report;
        }
        let entry = format!("{RUN_MARKER}={marker}");
        let entry = entry.as_bytes();
        let uid = unsafe { libc::geteuid() };
        let own_pid = unsafe { libc::getpid() };
        let Ok(pids) = platform::pids() else {
            report.failed += 1;
            return report;
        };
        let mut pending = Vec::new();
        for pid in pids {
            if pid <= 0 || pid == own_pid {
                continue;
            }
            let Ok(Some(identity)) = platform::identity(pid) else {
                continue;
            };
            if identity.uid != uid || !platform::has_marker(pid, entry) {
                continue;
            }
            report.matched += 1;
            if signal_verified(pid, identity, entry, libc::SIGTERM, &mut report) {
                pending.push((pid, identity));
            }
        }

        let term_sent_at = Instant::now();
        while !pending.is_empty() {
            pending.retain(|&(pid, identity)| match platform::identity(pid) {
                Ok(None) => {
                    report.exited_after_term += 1;
                    false
                }
                Ok(Some(current)) if current != identity => {
                    report.skipped += 1;
                    false
                }
                _ => true,
            });
            let remaining = grace.saturating_sub(term_sent_at.elapsed());
            if pending.is_empty() || remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
        for (pid, identity) in pending {
            if signal_verified(pid, identity, entry, libc::SIGKILL, &mut report) {
                report.killed += 1;
            }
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

        pub(super) fn identity(pid: libc::pid_t) -> io::Result<Option<Identity>> {
            match read_identity(pid) {
                Err(error) if gone(&error) => Ok(None),
                result => result,
            }
        }

        fn read_identity(pid: libc::pid_t) -> io::Result<Option<Identity>> {
            let stat = fs::read(format!("/proc/{pid}/stat"))?;
            // comm can contain spaces, closing parentheses, and non-UTF-8 bytes.
            let invalid = || io::Error::from(io::ErrorKind::InvalidData);
            let end = stat.iter().rposition(|&b| b == b')').ok_or_else(invalid)?;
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
            Ok(Some(Identity {
                uid,
                start: (start, 0),
            }))
        }

        pub(super) fn has_marker(pid: libc::pid_t, entry: &[u8]) -> bool {
            fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| matches_marker(&env, entry))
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

        pub(super) fn identity(pid: libc::pid_t) -> io::Result<Option<Identity>> {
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
            Ok(Some(Identity {
                uid: info.pbi_uid,
                start: (info.pbi_start_tvsec, info.pbi_start_tvusec),
            }))
        }

        const PROCARGS_ATTEMPTS: usize = 10;

        pub(super) fn has_marker(pid: libc::pid_t, entry: &[u8]) -> bool {
            let max_size = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
            if max_size <= 0 {
                return false;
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
            // The kernel can truncate to the supplied capacity and omit the
            // beginning of the buffer. Its layout is ambiguous in that case.
            status == 0
                && size < bytes.len()
                && bytes
                    .get(..size)
                    .and_then(environment)
                    .is_some_and(|env| matches_marker(env, entry))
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
