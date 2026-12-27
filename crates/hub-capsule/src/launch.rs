//! Only this single-threaded entry point calls Seatbelt, before any Tokio runtime.
use anyhow::{Context, Result, ensure};
use nix::libc;
use std::{
    io::{self, PipeWriter},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::Command,
};

pub fn enter() -> Result<()> {
    let mut args = std::env::args_os().skip(2);
    let fd: i32 = args
        .next()
        .and_then(|s| s.into_string().ok())
        .context("missing gate")?
        .parse()?;
    ensure!(fd >= 3, "invalid launch gate");
    let policy = args
        .next()
        .and_then(|s| s.into_string().ok())
        .context("missing policy")?;
    let mut target = Command::new(args.next().context("missing program")?);
    target.args(args);
    let mut ready = 0u8;
    // SAFETY: read at most one byte into a live byte. A malformed descriptor
    // yields EBADF. The helper owns this inherited pipe until exec.
    let size = unsafe { libc::read(fd, (&raw mut ready).cast(), 1) };
    ensure!(size == 1 && ready == 1, "lease registration cancelled");
    // SAFETY: no Rust object owns this inherited descriptor.
    unsafe { libc::close(fd) };
    if policy.is_empty() {
        return Err(target.exec().into());
    }
    let Err(error) = memcage_seatbelt::ffi::exec(&policy, &mut target);
    Err(error.into())
}

pub(crate) fn prepare(target: &Command, policy: &str) -> Result<(Command, PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("__launch")
        .arg(reader.as_raw_fd().to_string())
        .arg(policy)
        .arg(target.get_program())
        .args(target.get_args());
    for (name, value) in target.get_envs() {
        if let Some(v) = value {
            cmd.env(name, v);
        } else {
            cmd.env_remove(name);
        }
    }
    if let Some(dir) = target.get_current_dir() {
        cmd.current_dir(dir);
    }
    // SAFETY: the only operation after fork is async-signal-safe fcntl.
    // The pipe is owned by this closure. No policy or allocator runs here.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(reader.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((cmd, writer))
}
