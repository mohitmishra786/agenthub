//! A home folder with stand-ins for the programs of the vendors.
#![allow(dead_code)]
use anyhow::Result;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::{Command, Output, Stdio},
};

pub struct Home {
    pub dir: tempfile::TempDir,
    pub path: PathBuf,
}
impl Home {
    pub fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?;
        for name in ["bin", "work", "state"] {
            fs::create_dir(path.join(name))?;
        }
        fs::set_permissions(path.join("state"), fs::Permissions::from_mode(0o700))?;
        symlink(env!("CARGO_BIN_EXE_hub"), path.join("bin/ah"))?;
        Ok(Self { dir, path })
    }
    pub fn tool(&self, name: &str, script: &str) -> Result<()> {
        let path = self.path.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    pub fn config(&self, text: &str) -> Result<()> {
        fs::write(self.path.join("state/config.toml"), text)?;
        Ok(())
    }
    pub fn ah(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.path.join("bin/ah"));
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.path)
            .env("USER", "tester")
            .env("HUB", env!("CARGO_BIN_EXE_hub"))
            .env(
                "PATH",
                format!("{}/bin:/usr/bin:/bin:/usr/sbin", self.path.display()),
            )
            .env("AGENTHUB_HOME", self.path.join("state"))
            .env("MEMCAGE_STATE_DIR", self.path.join("runtime"))
            .env("MEMCAGE_CACHE_DIR", self.path.join("cache"))
            .env("AGENTHUB_TEST_PRESSURE", "/dev/null")
            .current_dir(self.path.join("work"))
            .stdin(Stdio::null());
        cmd
    }
    pub fn state(&self) -> Result<hub_store::Store> {
        hub_store::Store::open(&self.path.join("state"))
    }
}
pub fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    )
}
