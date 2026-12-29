//! Agent Skills: folders of instructions and scripts that several harnesses share.
//! Agents read them and never change them, because a changed skill would act in every
//! later session, outside of any sandbox too.
use crate::preset::{self, folder};
use anyhow::{Context, Result};
use hub_schema::{Config, Harness, HarnessKind};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
};

const KINDS: [HarnessKind; 4] = [
    HarnessKind::ClaudeCode,
    HarnessKind::Codex,
    HarnessKind::OpenCode,
    HarnessKind::GeminiCli,
];
/// Folders of a project that some harness loads skills from.
const PROJECT: &[&str] = &[
    ".agents/skills",
    ".agent/skills",
    ".claude/skills",
    ".codex/skills",
    ".gemini/skills",
    ".opencode/skill",
    ".opencode/skills",
];
/// Places in the home directory that no link may open.
const SECRETS: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".kube",
    ".docker",
    ".netrc",
    ".npmrc",
    ".password-store",
    ".config/gcloud",
    ".config/gh",
    ".claude.json",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".gemini/oauth_creds.json",
    ".gemini/antigravity-cli/antigravity-oauth-token",
    ".local/share/opencode",
    "Library",
];
/// More entries than any folder of skills has.
const MANY: usize = 2000;

/// The file that a path leads to, and every link on the way.
fn trace(path: &Path) -> Option<(PathBuf, Vec<PathBuf>)> {
    let parts = |path: &Path| -> Vec<OsString> {
        path.components()
            .rev()
            .map(|c| c.as_os_str().to_owned())
            .collect()
    };
    let (mut rest, mut at, mut links) = (parts(path), PathBuf::from("/"), vec![]);
    while let Some(part) = rest.pop() {
        match Path::new(&part).components().next()? {
            Component::RootDir => at = "/".into(),
            Component::ParentDir => {
                at.pop();
            }
            Component::Normal(name) => {
                at.push(name);
                if at.symlink_metadata().ok()?.is_symlink() {
                    rest.extend(parts(&fs::read_link(&at).ok()?));
                    links.push(at.clone());
                    at.pop();
                    if links.len() > 32 {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    Some((at, links))
}
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .take(MANY)
        .map(|e| e.path())
        .collect();
    all.sort();
    all
}
fn is_skill(dir: &Path) -> bool {
    dir.join("SKILL.md").is_file()
}
/// Whether a folder is made of skills, so that a link to it opens nothing else.
fn holds_skills(dir: &Path) -> bool {
    let named = dir
        .file_name()
        .is_some_and(|n| n == "skills" || n == "skill");
    is_skill(dir) || named && entries(dir).iter().any(|d| is_skill(d))
}

/// A folder that a harness looks for skills in.
struct Root {
    path: PathBuf,
    /// It belongs to the project, which somebody else may have written.
    foreign: bool,
}
fn own(kind: HarnessKind, home: &Path) -> Vec<PathBuf> {
    match kind {
        HarnessKind::ClaudeCode => {
            vec![folder("CLAUDE_CONFIG_DIR", home.join(".claude")).join("skills")]
        }
        HarnessKind::Codex => vec![folder("CODEX_HOME", home.join(".codex")).join("skills")],
        HarnessKind::OpenCode => {
            let dir = folder("XDG_CONFIG_HOME", home.join(".config")).join("opencode");
            // OpenCode also loads the skills of Claude Code.
            vec![
                dir.join("skill"),
                dir.join("skills"),
                home.join(".claude/skills"),
            ]
        }
        HarnessKind::GeminiCli => {
            let dir = folder("GEMINI_CLI_HOME", home.into()).join(".gemini");
            [
                "skills",
                "config/skills",
                "antigravity/skills",
                "antigravity-cli/skills",
            ]
            .map(|name| dir.join(name))
            .into()
        }
    }
}
/// `inside` is where the agent works, below the project.
fn roots(
    cfg: &Config,
    kind: Option<HarnessKind>,
    home: &Path,
    project: &Path,
    inside: &Path,
) -> Result<Vec<Root>> {
    let mut all = vec![home.join(".agents/skills"), home.join(".agent/skills")];
    all.extend(kind.into_iter().flat_map(|k| own(k, home)));
    for path in &cfg.skills.read {
        all.push(preset::expand(path)?);
    }
    let foreign = |path| Root {
        path,
        foreign: true,
    };
    let mut all: Vec<_> = all
        .into_iter()
        .map(|path| Root {
            path,
            foreign: false,
        })
        .collect();
    for dir in inside.ancestors().take_while(|d| d.starts_with(project)) {
        all.extend(PROJECT.iter().map(|name| foreign(dir.join(name))));
    }
    Ok(all)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Ready,
    Broken,
    Refused(&'static str),
}
struct Found {
    path: PathBuf,
    target: Option<PathBuf>,
    state: State,
}
#[derive(Default)]
struct Survey {
    roots: Vec<PathBuf>,
    /// Everything that may be read.
    open: BTreeSet<PathBuf>,
    links: BTreeSet<PathBuf>,
    found: Vec<Found>,
}
struct Rules<'a> {
    home: &'a Path,
    project: &'a Path,
    closed: Vec<PathBuf>,
}
impl Rules<'_> {
    /// Why a link must not open its target.
    fn refuse(&self, target: &Path, foreign: bool, survey: &Survey) -> Option<&'static str> {
        if survey.open.iter().any(|dir| target.starts_with(dir)) {
            return None;
        }
        if self.home.starts_with(target) {
            return Some("it leads to a folder around your home directory");
        }
        if self.closed.iter().any(|dir| overlaps(target, dir)) {
            return Some("it leads to a place for credentials or private data");
        }
        if foreign && !target.starts_with(self.project) {
            return Some("it belongs to the project and leads out of it");
        }
        None
    }
}
fn survey(rules: &Rules, roots: &[Root]) -> Survey {
    let mut s = Survey::default();
    let mut real = vec![];
    // The folders first, so that a link from one into another needs nothing else.
    for root in roots {
        s.roots.push(root.path.clone());
        let Some((dir, links)) = trace(&root.path).filter(|(dir, _)| dir.is_dir()) else {
            continue;
        };
        if let Some(why) = rules.refuse(&dir, root.foreign, &s) {
            s.found.push(Found {
                path: root.path.clone(),
                target: Some(dir),
                state: State::Refused(why),
            });
            continue;
        }
        s.links.extend(links);
        s.open.insert(dir.clone());
        real.push((root, dir));
    }
    for (root, dir) in real {
        for entry in entries(&dir) {
            visit(rules, &mut s, root, &entry, 0);
        }
    }
    s
}
/// Looks at an entry of a folder of skills, and at the entries of each skill.
fn visit(rules: &Rules, s: &mut Survey, root: &Root, path: &Path, depth: u32) {
    let linked = path.symlink_metadata().is_ok_and(|m| m.is_symlink());
    let mut real = path.to_owned();
    let mut target = None;
    let mut state = State::Ready;
    if linked {
        match trace(path) {
            None => state = State::Broken,
            Some((to, links)) => {
                let fits = depth == 0 && to.is_file() || holds_skills(&to);
                let known = s.open.iter().any(|dir| to.starts_with(dir));
                match rules.refuse(&to, root.foreign, s) {
                    Some(why) => state = State::Refused(why),
                    None if !fits && !known => {
                        state = State::Refused("it leads to something that is not a skill")
                    }
                    None => {
                        s.links.extend(links);
                        s.open.insert(to.clone());
                    }
                }
                real.clone_from(&to);
                target = Some(to);
            }
        }
    }
    let ready = state == State::Ready;
    let skill = ready && is_skill(&real);
    if skill && depth < 2 || !ready {
        s.found.push(Found {
            path: path.into(),
            target,
            state,
        });
    }
    // Skills can be grouped in folders, and their files can be links as well.
    if ready && real.is_dir() && depth < 2 {
        for entry in entries(&real) {
            let link = entry.symlink_metadata().is_ok_and(|m| m.is_symlink());
            if link || !skill && is_skill(&entry) {
                visit(rules, s, root, &entry, depth + 1);
            }
        }
    }
}
fn rules<'a>(cfg: &Config, home: &'a Path, project: &'a Path) -> Rules<'a> {
    let mut closed: Vec<_> = SECRETS.iter().map(|name| home.join(name)).collect();
    closed.push(cfg.home.clone());
    let targets: Vec<_> = closed
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    closed.extend(targets);
    Rules {
        home,
        project,
        closed,
    }
}

/// What the sandbox of an agent has to do about skills.
#[derive(Debug, Default)]
pub(crate) struct Grants {
    /// Resolved folders and files to read, and the links that lead there.
    pub read: Vec<PathBuf>,
    /// The same and more, which must not change.
    pub locked: Vec<PathBuf>,
    /// Folders of the agent itself that do not exist yet.
    pub missing: Vec<PathBuf>,
}
impl Grants {
    /// Rules that come after all others and decide. A folder could be moved away,
    /// changed there and moved back, so the folders around it stay in place. One that
    /// does not exist could be made elsewhere with skills in it and then moved here.
    pub fn rules(&self, home: &Path) -> String {
        let mut text = String::new();
        let mut around = BTreeSet::new();
        for path in &self.locked {
            let Some(name) = path.to_str().filter(|p| !p.contains(['\n', '\r'])) else {
                continue;
            };
            text.push_str(&format!(
                "(deny file-write* (subpath \"{}\"))\n",
                preset::quote(name)
            ));
            around.extend(
                path.ancestors()
                    .skip(1)
                    .take_while(|d| !home.starts_with(d) && d.components().count() > 2),
            );
        }
        for dir in around {
            let Some(name) = dir.to_str() else { continue };
            let create = match dir.symlink_metadata() {
                Ok(_) => "",
                Err(_) => " file-write-create",
            };
            text.push_str(&format!(
                "(deny file-write-unlink{create} (literal \"{}\"))\n",
                preset::quote(name)
            ));
        }
        text
    }
}
/// Folders that `ah` made for an agent, which may fill them but not create them.
/// Those that are still empty go away with the agent.
#[derive(Default)]
pub(crate) struct Made(Vec<PathBuf>);
impl Made {
    pub fn new(missing: &[PathBuf]) -> Result<Self> {
        let mut made = Self::default();
        for path in missing {
            let new: Vec<_> = path.ancestors().take_while(|d| !d.exists()).collect();
            for dir in new.into_iter().rev() {
                match std::fs::create_dir(dir) {
                    Ok(()) => made.0.push(dir.into()),
                    // Another agent that starts at the same time was faster.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(e).with_context(|| format!("cannot create {}", dir.display()));
                    }
                }
            }
        }
        Ok(made)
    }
}
impl Drop for Made {
    fn drop(&mut self) {
        for dir in self.0.iter().rev() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}
/// Parents of the folders of skills that the agent itself uses.
fn missing(
    cfg: &Config,
    kind: Option<HarnessKind>,
    home: &Path,
    project: &Path,
    inside: &Path,
) -> Vec<PathBuf> {
    let Some(kind) = kind else { return vec![] };
    let name = match kind {
        HarnessKind::ClaudeCode => ".claude",
        HarnessKind::Codex => ".codex",
        HarnessKind::OpenCode => ".opencode",
        HarnessKind::GeminiCli => ".gemini",
    };
    let foreign = home.join(".claude/skills");
    let mut all: Vec<_> = own(kind, home)
        .iter()
        .filter(|p| kind == HarnessKind::ClaudeCode || **p != foreign)
        .filter_map(|p| p.parent().map(Path::to_owned))
        .collect();
    if !cfg.read_only {
        all.extend([project.join(name), inside.join(name)]);
    }
    all.retain(|p| p.symlink_metadata().is_err());
    all.sort();
    all.dedup();
    all
}
pub(crate) fn grants(
    cfg: &Config,
    kind: Option<HarnessKind>,
    home: &Path,
    project: &Path,
    inside: &Path,
) -> Result<Grants> {
    let roots = roots(cfg, kind, home, project, inside)?;
    let s = survey(&rules(cfg, home, project), &roots);
    let mut grants = Grants {
        missing: missing(cfg, kind, home, project, inside),
        ..Default::default()
    };
    if cfg.skills.enabled {
        grants.read.extend(s.open.iter().chain(&s.links).cloned());
    }
    grants.locked = s.roots;
    grants.locked.extend(s.open);
    grants.locked.extend(s.links);
    // The user can open the folders of another harness to this one.
    grants
        .locked
        .extend(KINDS.iter().flat_map(|kind| own(*kind, home)));
    for path in &mut grants.locked {
        // Folders that do not exist yet are protected as well.
        if path.symlink_metadata().is_err() {
            *path = memcage_seatbelt::paths::resolve(path)?;
        }
        *path = memcage_seatbelt::paths::redirect_private(path);
    }
    grants.locked.sort();
    grants.locked.dedup();
    Ok(grants)
}

/// Every skill that some agent finds, for people and programs.
pub fn list(cfg: &Config, inside: &Path) -> Result<Value> {
    let home = preset::home()?;
    let inside = inside.canonicalize()?;
    let project = preset::project(&inside).unwrap_or_else(|_| inside.clone());
    let rules = rules(cfg, &home, &project);
    let names = KINDS.iter().map(|k| Harness::from(*k));
    let mut rows: BTreeMap<PathBuf, (Vec<String>, Found)> = BTreeMap::new();
    for h in names {
        let mut roots = roots(cfg, h.kind, &home, &project, &inside)?;
        // Other harnesses do not look at these.
        let mine = match h.kind {
            Some(HarnessKind::ClaudeCode) => &[".claude/"][..],
            Some(HarnessKind::Codex) => &[".codex/"],
            Some(HarnessKind::GeminiCli) => &[".gemini/"],
            _ => &[".opencode/", ".claude/"],
        };
        roots.retain(|r| {
            let dir = r.path.strip_prefix(&project).unwrap_or(&r.path);
            !r.foreign
                || dir
                    .to_str()
                    .is_some_and(|d| d.contains(".agent") || mine.iter().any(|m| d.contains(m)))
        });
        for found in survey(&rules, &roots).found {
            rows.entry(found.path.clone())
                .or_insert_with(|| (vec![], found))
                .0
                .push(h.name.clone());
        }
    }
    let rows: Vec<_> = rows
        .into_values()
        .map(|(agents, found)| {
            let (state, reason) = match found.state {
                State::Ready if cfg.skills.enabled => ("ready", None),
                State::Ready => ("closed", Some("skills are disabled in config.toml")),
                State::Broken => ("broken", Some("the link leads nowhere")),
                State::Refused(why) => ("refused", Some(why)),
            };
            json!({
                "name": found.path.file_name().map(|n| n.to_string_lossy()),
                "folder": found.path.parent(),
                "target": found.target,
                "agents": agents,
                "state": state,
                "reason": reason,
            })
        })
        .collect();
    Ok(json!({"version":1,"enabled":cfg.skills.enabled,"skills":rows}))
}
