//! Ways out for a packet that need no other agent: the clipboard and files that are
//! never overwritten.
use crate::{PLACE, Packet, local};
use anyhow::{Context, Result, ensure};
use hub_schema::{Config, private_dir};
use hub_store::{hash, millis};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Debug, Clone, PartialEq)]
pub struct Saved {
    pub path: PathBuf,
    pub diff: Option<PathBuf>,
}
/// Where the handoffs of a project are. Projects may share a name.
pub fn place(cfg: &Config, project: &Path) -> PathBuf {
    let name: String = project
        .file_name()
        .map_or("work".into(), |n| n.to_string_lossy())
        .chars()
        .take(48)
        .map(|c| {
            if c.is_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = hub_redact::clean(name.trim_start_matches('.'));
    let name = name.replace(['[', ']'], "");
    let id = &hash(project.as_os_str().as_encoded_bytes())[..6];
    cfg.home.join("handoffs").join(format!("{name}-{id}"))
}
fn create(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}
/// Appends in one step while others do the same.
fn append(path: &Path, title: &str, text: &str) -> Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    f.lock()?;
    let start = if f.metadata()?.len() == 0 { title } else { "" };
    f.write_all(format!("{start}{text}").as_bytes())?;
    Ok(())
}
/// Writes a new file for the packet and notes it in the index of the project. The whole
/// diff goes next to it if the packet has only a part.
pub fn save_file(cfg: &Config, p: &Packet) -> Result<Saved> {
    save_at(cfg, p, None).map(|s| s.expect("a new name is found"))
}
/// The name of a file for a moment, without its ending.
fn name_at(p: &Packet, ms: i64) -> String {
    let t = local(ms);
    let id: String = p.session.as_ref().map_or("manual".into(), |s| {
        s.id.chars()
            .filter(char::is_ascii_alphanumeric)
            .take(8)
            .collect()
    });
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}_{id}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    )
}
/// Saves the packet of a moment only once, whoever comes first.
pub(crate) fn save_at(cfg: &Config, p: &Packet, once: Option<i64>) -> Result<Option<Saved>> {
    let dir = place(cfg, &p.project);
    private_dir(&cfg.home.join("handoffs"))?;
    private_dir(&dir)?;
    let stem = name_at(p, once.unwrap_or_else(millis));
    let mut n = 1;
    let (mut file, path) = loop {
        let more = if n > 1 {
            format!("-{n}")
        } else {
            String::new()
        };
        let path = dir.join(format!("{stem}{more}.md"));
        match create(&path) {
            Ok(file) => break (file, path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if once.is_some() {
                    return Ok(None);
                }
                ensure!(n < 1000, "too many handoffs at once");
                n += 1
            }
            Err(e) => return Err(e).context("cannot write the handoff"),
        }
    };
    let mut diff = None;
    if let Some(text) = &p.diff {
        let to = path.with_extension("diff");
        create(&to)?.write_all(text.as_bytes())?;
        diff = Some(to);
    }
    file.write_all(p.text.replace(PLACE, &whole(diff.as_deref())).as_bytes())?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let harness = p.session.as_ref().map_or("-", |s| &s.origin);
    let goal: String = p.goal.replace('|', "/").chars().take(100).collect();
    let (_, id) = stem.split_once('_').unwrap_or_default();
    append(
        &dir.join("INDEX.md"),
        &format!(
            "# Handoffs of {}\n\n| File | Agent | Session | Request |\n| --- | --- | --- | --- |\n",
            hub_redact::clean(&p.project.to_string_lossy())
        ),
        &format!("| [{name}]({name}) | {harness} | {id} | {goal} |\n"),
    )?;
    if chronicled(cfg, &p.project) {
        let entry = chronicle(p, &name);
        append(&dir.join("CHRONICLE.md"), "# Chronicle\n", &entry)?;
    }
    Ok(Some(Saved { path, diff }))
}
/// Where the reader finds the whole diff.
pub fn whole(file: Option<&Path>) -> String {
    match file {
        Some(path) => format!("`{}`", path.display()),
        None => "run `git diff HEAD`".into(),
    }
}
fn chronicled(cfg: &Config, project: &Path) -> bool {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    cfg.handoff.chronicle.iter().any(|dir| {
        let dir = match dir.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => dir.into(),
        };
        dir.canonicalize().is_ok_and(|d| d == project)
    })
}
/// What stays interesting for longer: the decisions, or else the last conclusion.
fn chronicle(p: &Packet, name: &str) -> String {
    let decisions = p.summary.as_ref().and_then(|s| {
        let (_, rest) = s.body.split_once("Decisions")?;
        let text = rest.trim_start_matches([':', '*', '#', ' ', '\n']);
        Some(text.split("\n#").next().unwrap_or(text).trim().to_owned())
    });
    let body = decisions
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "No decisions were recorded.".into());
    format!(
        "\n## {} [{name}]({name})\n\nRequest: {}\n\n{body}\n",
        crate::clock(millis()),
        p.goal
    )
}
/// Puts a packet on the clipboard of macOS.
pub fn copy(text: &str) -> Result<()> {
    let program =
        std::env::var_os("AGENTHUB_CLIPBOARD").unwrap_or_else(|| "/usr/bin/pbcopy".into());
    let mut child = Command::new(program)
        // Without this, it reads other characters than those of English as Mac Roman.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot start pbcopy")?;
    child
        .stdin
        .take()
        .context("no input")?
        .write_all(text.as_bytes())?;
    ensure!(child.wait()?.success(), "pbcopy failed");
    Ok(())
}
#[cfg(test)]
pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}
#[cfg(test)]
pub fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().unwrap().permissions().mode() & 0o777
}
