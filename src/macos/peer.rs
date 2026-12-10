use std::{mem::MaybeUninit, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

pub(crate) fn process_instance(pid: u32) -> Option<u64> {
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: libproc receives exactly the space for one proc_bsdinfo. The
    // structure is read only after the kernel reports a complete record.
    let info = unsafe {
        if libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        ) != size
        {
            return None;
        }
        info.assume_init()
    };
    // SAFETY: geteuid takes no arguments and has no lifetime requirements.
    if info.pbi_pid != pid as u32 || info.pbi_uid != unsafe { libc::geteuid() } {
        return None;
    }
    info.pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(info.pbi_start_tvusec)
}

pub(crate) async fn verify_model_connection(
    pid: u32,
    instance: u64,
    model_port: u16,
    client_port: u16,
) -> bool {
    if instance == 0 || process_instance(pid) != Some(instance) {
        return false;
    }
    let name = format!("n127.0.0.1:{model_port}->127.0.0.1:{client_port}");
    let owner = format!("p{pid}");
    let mut command = Command::new("/usr/sbin/lsof");
    command
        .args([
            "-nP",
            "-a",
            "-p",
            &pid.to_string(),
            &format!("-i4TCP@127.0.0.1:{client_port}"),
            "-sTCP:ESTABLISHED",
            "-Fpn",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(mut probe) = command.spawn() else {
        return false;
    };
    let Some(stdout) = probe.stdout.take() else {
        return false;
    };
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        stdout.take(8193).read_to_end(&mut bytes).await?;
        probe.wait().await
    })
    .await;
    let Ok(Ok(status)) = result else {
        let _ = probe.kill().await;
        return false;
    };
    let Ok(rows) = std::str::from_utf8(&bytes) else {
        return false;
    };
    status.success()
        && bytes.len() <= 8192
        && rows.lines().next() == Some(owner.as_str())
        && rows.lines().any(|line| line == name)
        && process_instance(pid) == Some(instance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requires_the_exact_live_process_and_connection() {
        let server = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = server.local_addr().unwrap().port();
        let (client, accepted) = tokio::join!(
            tokio::net::TcpStream::connect(server.local_addr().unwrap()),
            server.accept()
        );
        let client = client.unwrap();
        let (_owned_peer, _) = accepted.unwrap();
        let ephemeral = client.local_addr().unwrap().port();
        let pid = std::process::id();
        let instance = process_instance(pid).unwrap();
        assert!(!verify_model_connection(pid, instance + 1, port, ephemeral).await);
        assert!(!verify_model_connection(pid, instance, port, 0).await);
        assert!(verify_model_connection(pid, instance, port, ephemeral).await);
    }
}
