//! `hub statusline` is the status line of Claude Code in agents that `ah` starts. It tells
//! the hub how much of the limits is used, and then runs the status line of the user.
use anyhow::Result;
use hub_acp::relay::{self, Service};
use std::{
    io::{Read, Write},
    net::Shutdown,
    process::{Command, ExitCode, Stdio},
};

pub fn run() -> Result<ExitCode> {
    let mut input = vec![];
    std::io::stdin().take(1 << 20).read_to_end(&mut input)?;
    // The line has to appear, whatever happens to the hub.
    if let Ok(Some(mut socket)) = relay::connect(Service::Status) {
        let _ = socket.write_all(&input);
        let _ = socket.shutdown(Shutdown::Write);
    }
    let mut args = std::env::args_os().skip(2);
    if args.next().is_some_and(|a| a == "--then")
        && let Some(command) = args.next()
    {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&input);
        }
        let code = child.wait()?.code().and_then(|c| u8::try_from(c).ok());
        return Ok(ExitCode::from(code.unwrap_or(1)));
    }
    if let Ok(v) = serde_json::from_slice(&input) {
        println!("{}", hub_acp::sense::line(&v));
    }
    Ok(ExitCode::SUCCESS)
}
