#![cfg(all(target_os = "linux", feature = "desktop"))]

use std::process::Command;

#[test]
fn private_worker_disables_inherited_request_logging() {
    let output = Command::new("python3")
        .args([
            "-I",
            "-c",
            r#"
import os, pathlib, subprocess, sys, tempfile

with tempfile.TemporaryDirectory() as directory:
    work = pathlib.Path(directory)
    frame = '{"images":["c3ludGhldGlj"]}'
    (work / "serve").write_text("""
if [ "$OLLAMA_DEBUG_LOG_REQUESTS" = true ]; then
    printf '%s' "$SYNTHETIC_REQUEST" > archived
fi
printf '%s' "$SYNTHETIC_REQUEST" > processed
""")
    with subprocess.Popen([sys.argv[1], "--supervise-ollama", "/bin/sh"],
                          cwd=work, stdin=subprocess.PIPE,
                          env={**os.environ, "SYNTHETIC_REQUEST": frame,
                               "OLLAMA_DEBUG_LOG_REQUESTS": "true"}) as worker:
        assert worker.wait(timeout=5) == 0
    assert (work / "processed").read_text() == frame
    assert not (work / "archived").exists()
"#,
            env!("CARGO_BIN_EXE_linux-desktop-mcp"),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn supervisor_resets_inherited_sigchld_ignore() {
    let output = Command::new("python3")
        .args([
            "-I",
            "-c",
            r#"
import signal, subprocess, sys

def ignore_sigchld():
    signal.signal(signal.SIGCHLD, signal.SIG_IGN)

with subprocess.Popen([sys.argv[1], "--supervise-ollama", "/bin/true"],
                      stdin=subprocess.PIPE, preexec_fn=ignore_sigchld) as supervisor:
    # Keep the owner pipe open and let the server exit first.
    try:
        assert supervisor.wait(timeout=5) == 0
    finally:
        if supervisor.poll() is None:
            supervisor.kill()
"#,
            env!("CARGO_BIN_EXE_linux-desktop-mcp"),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn private_workers_are_reaped_when_the_server_exits_or_the_panel_dies() {
    // Use a separate subreaper as the test harness so even a killed mock panel
    // leaves no supervisor zombies. The worker deliberately escapes its server's group.
    let output = Command::new("python3")
        .args(["-I", "-c", r#"
import ctypes, os, pathlib, signal, subprocess, sys, tempfile, time

assert ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0  # PR_SET_CHILD_SUBREAPER

def wait_until(predicate):
    until = time.monotonic() + 5
    while not predicate():
        if time.monotonic() >= until:
            raise AssertionError("Timed out waiting for private Ollama process tree")
        time.sleep(0.01)

def reap():
    for _ in range(50):
        try:
            pid, status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return True
        if not pid:
            return False
    return False

for stop in ("server", "panel"):
    with tempfile.TemporaryDirectory() as directory:
        path = pathlib.Path(directory)
        (path / 'serve').write_text("""
echo $$ > leader
setsid sh -c 'echo $$ > worker; exec sleep 12' &
wait
""")
        owner = os.fork()
        if owner == 0:
            os.chdir(path)
            with (path / 'receipt').open('wb') as receipt:
                supervisor = subprocess.Popen([sys.argv[1], "--supervise-ollama", "/bin/sh"],
                                              stdin=subprocess.PIPE, stdout=receipt, process_group=0)
            result = supervisor.wait(timeout=12)
            os._exit(result)
        try:
            wait_until(lambda: (path / 'worker').is_file() and (path / 'worker').read_text().strip())
            leader = int((path / 'leader').read_text())
            worker = int((path / 'worker').read_text())
            wait_until(lambda: (path / 'receipt').stat().st_size > 0)
            assert (path / 'receipt').read_text() == f"{leader}\n"
            assert os.getpgid(worker) != os.getpgid(leader)
            os.kill(leader if stop == "server" else owner, signal.SIGKILL)
            wait_until(reap)
            assert not pathlib.Path(f'/proc/{leader}').exists()
            assert not pathlib.Path(f'/proc/{worker}').exists()
        finally:
            # Every remaining direct child belongs to this isolated fixture, including
            # grandchildren reparented here if the supervisor itself failed.
            def cleanup():
                if reap():
                    return True
                for child in pathlib.Path('/proc').glob('[0-9]*/status'):
                    try:
                        info = child.read_bytes().splitlines()
                    except (FileNotFoundError, PermissionError, ProcessLookupError):
                        continue
                    if b'PPid:\t' + str(os.getpid()).encode() not in info:
                        continue
                    pid = int(child.parent.name)
                    try:
                        os.kill(int(pid), signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                return False
            wait_until(cleanup)
"#, env!("CARGO_BIN_EXE_linux-desktop-mcp")])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
