//! Own the private Ollama process tree independently of the GTK panel.
//! The panel holds the only writer for our stdin pipe throughout model setup and use.
use std::{
    ffi::OsStr,
    fs, io,
    io::Write as _,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::Duration,
};

const CHILDREN: &str = "/proc/thread-self/children";

enum ChildSource {
    ThreadFile,
    ProcDirectory,
}

pub(crate) fn check_process_tree_support() -> io::Result<()> {
    ChildSource::detect().map(|_| ())
}

impl ChildSource {
    fn detect() -> io::Result<Self> {
        if fs::read_to_string(CHILDREN).is_ok() {
            return Ok(Self::ThreadFile);
        }
        let error = "Private Ollama needs a readable children file or an unrestricted /proc in its own PID namespace to stop its workers";
        let pid = std::process::id().to_string();
        let usable = || -> io::Result<bool> {
            if fs::read_link("/proc/self")?.as_os_str() != OsStr::new(&pid) {
                return Ok(false);
            }
            let mounts = fs::read_to_string("/proc/self/mountinfo")?;
            if !unfiltered_proc(&mounts) {
                return Ok(false);
            }
            for entry in fs::read_dir("/proc")? {
                if entry?.file_name() == OsStr::new(&pid) {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        match usable() {
            Ok(true) => Ok(Self::ProcDirectory),
            Ok(false) => Err(io::Error::other(error)),
            Err(cause) => Err(io::Error::new(cause.kind(), format!("{error}: {cause}"))),
        }
    }

    fn stop_children(&self) -> io::Result<()> {
        match self {
            Self::ThreadFile => {
                for child in fs::read_to_string(CHILDREN)?.split_whitespace() {
                    let pid = child.parse::<libc::pid_t>().map_err(io::Error::other)?;
                    // SAFETY: procfs lists direct children of this single-threaded subreaper.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
            Self::ProcDirectory => {
                for entry in fs::read_dir("/proc")? {
                    let name = entry?.file_name();
                    let Some(pid) = name.to_str().and_then(|s| s.parse::<libc::pid_t>().ok())
                    else {
                        continue;
                    };
                    if pid > 0 && is_direct_child(pid)? {
                        // SAFETY: waitid established parenthood. SIGCHLD is waitable and
                        // only this thread can reap the child and release its PID.
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                }
            }
        }
        Ok(())
    }
}

// Do not rely on directory enumeration when the procfs mount can hide children.
fn unfiltered_proc(mounts: &str) -> bool {
    let mut found = false;
    for line in mounts.lines() {
        let Some((location, fs)) = line.split_once(" - ") else {
            continue;
        };
        if location.split_whitespace().nth(4) != Some("/proc") {
            continue;
        }
        let mut fields = fs.split_whitespace();
        if fields.next() != Some("proc") {
            return false;
        }
        let options = fields.nth(1).unwrap_or("");
        if options
            .split(',')
            .filter_map(|s| s.strip_prefix("hidepid="))
            .any(|v| v != "0" && v != "off")
        {
            return false;
        }
        found = true;
    }
    found
}

fn is_direct_child(pid: libc::pid_t) -> io::Result<bool> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: the kernel writes the result. WNOHANG also succeeds for a running
        // child. WNOWAIT preserves exited children, and their PIDs, until waitpid.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ECHILD | libc::ESRCH) => return Ok(false),
            Some(libc::EINTR) => continue,
            _ => return Err(error),
        }
    }
}

pub(crate) fn run(executable: &OsStr) -> io::Result<()> {
    // Exec preserves an ignored signal. Restore waitable child exits so the
    // kernel keeps the server PID reserved until we explicitly reap it.
    // SAFETY: this standalone helper is single-threaded and installs the
    // default disposition, without invoking a user-defined signal handler.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the flag takes an integer argument and changes only this helper process.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // Verify we can discover adopted grandchildren before starting anything.
    let children = ChildSource::detect()?;
    if owner_closed(0)? {
        return Ok(());
    }
    let server = Command::new(executable)
        .arg("serve")
        // The private worker receives live frames. Ollama can archive full request bodies.
        .env("OLLAMA_DEBUG_LOG_REQUESTS", "false")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    let leader = server.id() as libc::pid_t;
    // stdout is reserved for this one ownership handshake. A lost reader must
    // not let an early return bypass supervision or descendant cleanup.
    let _ = writeln!(io::stdout().lock(), "{leader}");
    let outcome = monitor(leader);
    // monitor leaves an exited leader unreaped. Its process group ID still belongs to us.
    // SAFETY: leader is the PID of the child we just placed in its own group.
    unsafe { libc::killpg(leader, libc::SIGKILL) };
    reap_tree(children)?;
    outcome
}

fn owner_closed(timeout_ms: i32) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: fd is one initialized pollfd and its borrow lasts throughout the call.
        let count = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
        if count >= 0 {
            return Ok(count != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

// Reap orphaned helpers during normal operation too. Keep the server's PID reserved for shutdown.
fn monitor(leader: libc::pid_t) -> io::Result<()> {
    while !owner_closed(100)? {
        loop {
            // SAFETY: waitid initializes this output record. Zero initialization lets us
            // distinguish WNOHANG with no waitable child by its zero si_pid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: info is writable and no other thread waits on these children.
            if unsafe {
                libc::waitid(
                    libc::P_ALL,
                    0,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            } < 0
            {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            // SAFETY: info contains the SIGCHLD fields returned by waitid.
            let pid = unsafe { info.si_pid() };
            if pid == 0 {
                break;
            }
            if pid == leader {
                // SAFETY: si_status is valid for a waitable child.
                return if info.si_code == libc::CLD_EXITED && unsafe { info.si_status() } == 0 {
                    Ok(())
                } else {
                    Err(io::Error::other("Ollama exited unsuccessfully"))
                };
            }
            // SAFETY: waitid identified an exited, unreaped direct child.
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        }
    }
    Ok(())
}

fn reap_tree(mut children: ChildSource) -> io::Result<()> {
    let mut waiting_for_proc = false;
    loop {
        // SAFETY: wait only on children of this standalone, single-threaded helper.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            -1 => {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ECHILD) {
                    return Ok(());
                }
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            0 => (),
            _ => continue,
        }
        // A descendant may leave Ollama's group or session. As a subreaper we adopt
        // it when its parent exits. No one else can reap our children or reuse their
        // PIDs between reading this list and signaling them.
        if let Err(error) = children.stop_children() {
            // A remount during teardown must not orphan a detached worker. Retain
            // subreaper ownership and retry until the kernel reports ECHILD.
            if !waiting_for_proc {
                eprintln!("Cannot inspect Ollama workers during cleanup: {error}");
                waiting_for_proc = true;
            }
            if let Ok(source) = ChildSource::detect() {
                children = source;
            }
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        waiting_for_proc = false;
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pid_enumeration_requires_an_unfiltered_procfs_mount() {
        let mount = "1 2 0:5 / /proc rw - proc proc rw";
        assert!(super::unfiltered_proc(mount));
        assert!(super::unfiltered_proc(&format!("{mount},hidepid=0")));
        assert!(!super::unfiltered_proc(&format!("{mount},hidepid=2")));
        assert!(!super::unfiltered_proc(&format!(
            "{mount},hidepid=ptraceable"
        )));
        assert!(!super::unfiltered_proc(
            "1 2 0:5 / /proc rw - tmpfs tmpfs rw"
        ));
        assert!(!super::unfiltered_proc(""));
    }
}
