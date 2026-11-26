// SPDX-License-Identifier: MIT

use std::{
    fs,
    io::{self, Read},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

use super::{
    InstallCancel, InstallRequest, InstallStop, UpdateInstall, finalize_staged_install,
    is_release_token, stage_verified_binary,
};

const LOCAL_UPDATER_REL_PATH: &str = "strata/local-updater";
const BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const TERM_GRACE: Duration = Duration::from_secs(3);
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_LINE_BYTES: usize = 4 * 1024;

/// Returns the executable local-builder hook at `$XDG_CONFIG_HOME/strata/local-updater`
/// when present and executable.
pub(super) fn configured_script() -> Option<PathBuf> {
    configured_script_in(&glib::user_config_dir())
}

fn configured_script_in(config_dir: &Path) -> Option<PathBuf> {
    let path = config_dir.join(LOCAL_UPDATER_REL_PATH);
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() || (metadata.permissions().mode() & 0o111) == 0 {
        return None;
    }
    Some(path)
}

pub(super) fn run_local_build(
    script: &Path,
    request: &InstallRequest,
    cancel: &InstallCancel,
    workdir: &Path,
    exe_dir: &Path,
    current_exe: &Path,
    progress: &Sender<UpdateInstall>,
) -> Result<(), InstallStop> {
    if !is_release_token(&request.tag) {
        return Err(InstallStop::Failed(
            "The release names an invalid version tag.".to_owned(),
        ));
    }
    let output_binary = workdir.join("strata");
    let metadata_dir = workdir.join("metadata");
    fs::create_dir_all(&metadata_dir).map_err(|error| crate::services::io_error_message(&error))?;

    let _sent = progress.send(UpdateInstall::Building {
        status: format!("Starting local build for {}…", request.tag),
        percent: None,
    });

    execute_builder_script(
        script,
        &request.tag,
        &output_binary,
        &metadata_dir,
        cancel,
        progress,
        BUILD_TIMEOUT,
    )?;

    if !output_binary.is_file() {
        return Err(InstallStop::Failed(
            "Local build succeeded without producing a Strata binary.".to_owned(),
        ));
    }

    let _sent = progress.send(UpdateInstall::Verifying);
    cancel.check()?;
    let staged = stage_verified_binary(&output_binary, workdir)?;
    finalize_staged_install(
        &metadata_dir,
        staged,
        exe_dir,
        current_exe,
        cancel,
        progress,
    )
}

fn execute_builder_script(
    script: &Path,
    tag: &str,
    output_binary: &Path,
    metadata_dir: &Path,
    cancel: &InstallCancel,
    progress: &Sender<UpdateInstall>,
    timeout: Duration,
) -> Result<(), InstallStop> {
    cancel.check()?;
    let mut command = Command::new(script);
    command
        .arg(tag)
        .arg(output_binary)
        .arg(metadata_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().map_err(|error| {
        InstallStop::Failed(format!(
            "Could not start local updater “{}”: {}",
            script.display(),
            crate::services::io_error_detail(&error)
        ))
    })?;

    let outcome = monitor_builder_child(&mut child, cancel, progress, timeout);
    if outcome.is_err() {
        terminate_child(&mut child);
    }
    outcome
}

fn monitor_builder_child(
    child: &mut Child,
    cancel: &InstallCancel,
    progress: &Sender<UpdateInstall>,
    timeout: Duration,
) -> Result<(), InstallStop> {
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| InstallStop::Failed("Missing local updater stdout".to_owned()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| InstallStop::Failed("Missing local updater stderr".to_owned()))?;
    rustix::fs::fcntl_setfl(&stdout, rustix::fs::OFlags::NONBLOCK)
        .map_err(|error| crate::services::io_error_message(&error.into()))?;
    rustix::fs::fcntl_setfl(&stderr, rustix::fs::OFlags::NONBLOCK)
        .map_err(|error| crate::services::io_error_message(&error.into()))?;

    let mut line_buffer = Vec::new();
    let mut stderr_tail = Vec::new();
    let mut reported_error: Option<String> = None;
    let deadline = Instant::now() + timeout;

    loop {
        cancel.check()?;
        if Instant::now() >= deadline {
            return Err(InstallStop::Failed(
                "Local Strata build timed out.".to_owned(),
            ));
        }
        drain_stdout(&mut stdout, &mut line_buffer, progress, &mut reported_error)?;
        drain_stderr(&mut stderr, &mut stderr_tail)?;

        if let Some(status) = child
            .try_wait()
            .map_err(|error| crate::services::io_error_message(&error))?
        {
            drain_stdout(&mut stdout, &mut line_buffer, progress, &mut reported_error)?;
            drain_stderr(&mut stderr, &mut stderr_tail)?;
            if !line_buffer.is_empty() {
                handle_output_line(&line_buffer, progress, &mut reported_error);
                line_buffer.clear();
            }
            if status.success() {
                return Ok(());
            }
            let detail = reported_error.unwrap_or_else(|| {
                let tail = String::from_utf8_lossy(&stderr_tail).trim().to_owned();
                if tail.is_empty() {
                    format!("Local build exited with status {status}")
                } else {
                    tail.lines().last().unwrap_or(&tail).to_owned()
                }
            });
            return Err(InstallStop::Failed(detail));
        }

        std::thread::sleep(Duration::from_millis(50));
    }
}

fn drain_stdout(
    reader: &mut impl Read,
    buffer: &mut Vec<u8>,
    progress: &Sender<UpdateInstall>,
    reported_error: &mut Option<String>,
) -> Result<(), InstallStop> {
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                for &byte in &chunk[..count] {
                    if byte == b'\n' {
                        handle_output_line(buffer, progress, reported_error);
                        buffer.clear();
                    } else if buffer.len() < MAX_LINE_BYTES {
                        buffer.push(byte);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(crate::services::io_error_message(&error).into());
            }
        }
    }
}

fn drain_stderr(reader: &mut impl Read, tail: &mut Vec<u8>) -> Result<(), InstallStop> {
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                tail.extend_from_slice(&chunk[..count]);
                if tail.len() > MAX_STDERR_BYTES {
                    let drop_count = tail.len() - MAX_STDERR_BYTES;
                    tail.drain(..drop_count);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(crate::services::io_error_message(&error).into());
            }
        }
    }
}

fn handle_output_line(
    raw: &[u8],
    progress: &Sender<UpdateInstall>,
    reported_error: &mut Option<String>,
) {
    let line = String::from_utf8_lossy(raw);
    let line = line.trim();
    if let Some(rest) = line.strip_prefix("PROGRESS ") {
        if let Some((pct_token, message)) = rest.split_once(' ') {
            let status = message.trim();
            if !status.is_empty() {
                let percent = if pct_token == "-" {
                    None
                } else {
                    pct_token.parse::<u8>().ok().map(|value| value.min(100))
                };
                let _sent = progress.send(UpdateInstall::Building {
                    status: status.to_owned(),
                    percent,
                });
            }
        }
    } else if let Some(message) = line.strip_prefix("ERROR ") {
        let message = message.trim();
        if !message.is_empty() {
            *reported_error = Some(message.to_owned());
        }
    }
}

/// Sends SIGTERM first so the builder script's trap can kill cargo and remove its temp worktree.
fn terminate_child(child: &mut Child) {
    if let Ok(raw_pid) = i32::try_from(child.id())
        && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
        && let Ok(fd) = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
    {
        let _signalled = rustix::process::pidfd_send_signal(&fd, rustix::process::Signal::TERM);
        let deadline = Instant::now() + TERM_GRACE;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    let _killed = child.kill();
    let _waited = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn configured_script_requires_executable_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(configured_script_in(dir.path()).is_none());

        let hook = dir.path().join(LOCAL_UPDATER_REL_PATH);
        fs::create_dir_all(hook.parent().expect("parent")).expect("mkdir");
        fs::write(&hook, "#!/bin/sh\nexit 0\n").expect("write");
        assert!(configured_script_in(dir.path()).is_none());

        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(configured_script_in(dir.path()), Some(hook));
    }

    #[test]
    fn execute_builder_script_streams_progress_and_captures_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("builder.sh");
        let output = dir.path().join("strata");
        let meta = dir.path().join("meta");
        fs::create_dir_all(&meta).expect("meta");
        fs::write(
            &script,
            "#!/usr/bin/env bash\n\
             echo 'PROGRESS 25 Rebasing local patches…'\n\
             echo 'PROGRESS - Compiling crates…'\n\
             echo 'ERROR Rebase hit a conflict'\n\
             exit 1\n",
        )
        .expect("write");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let (tx, rx) = mpsc::channel();
        let err = execute_builder_script(
            &script,
            "v1.2.3",
            &output,
            &meta,
            &InstallCancel::new(),
            &tx,
            Duration::from_secs(5),
        )
        .expect_err("script should fail");

        assert!(
            matches!(err, InstallStop::Failed(ref msg) if msg == "Rebase hit a conflict"),
            "unexpected error: {err:?}"
        );
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            events,
            vec![
                UpdateInstall::Building {
                    status: "Rebasing local patches…".to_owned(),
                    percent: Some(25),
                },
                UpdateInstall::Building {
                    status: "Compiling crates…".to_owned(),
                    percent: None,
                },
            ]
        );
    }

    #[test]
    fn execute_builder_script_honors_cancel_with_sigterm_cleanup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("slow.sh");
        let marker = dir.path().join("cleaned-up");
        let output = dir.path().join("strata");
        let meta = dir.path().join("meta");
        fs::create_dir_all(&meta).expect("meta");
        fs::write(
            &script,
            format!(
                "#!/usr/bin/env bash\n\
                 trap 'touch \"{}\"; exit 143' TERM\n\
                 echo 'PROGRESS 10 Waiting…'\n\
                 sleep 30 &\n\
                 wait $!\n",
                marker.display()
            ),
        )
        .expect("write");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let cancel = InstallCancel::new();
        let cancel_trigger = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = rx.recv_timeout(Duration::from_secs(2));
            let _ = cancel_trigger.cancel();
        });

        let outcome = execute_builder_script(
            &script,
            "v1.2.3",
            &output,
            &meta,
            &cancel,
            &tx,
            Duration::from_secs(10),
        );
        waiter.join().expect("join");
        assert!(matches!(outcome, Err(InstallStop::Cancelled)));
        assert!(marker.exists(), "builder trap should run on cancel");
    }
}
