//! Resolve the same log locations for diagnostics and ingest.
use hub_schema::{Config, HarnessKind};
use std::{
    env,
    path::{Path, PathBuf},
};

pub const HARNESSES: [HarnessKind; 4] = [
    HarnessKind::ClaudeCode,
    HarnessKind::Codex,
    HarnessKind::GeminiCli,
    HarnessKind::OpenCode,
];

pub fn roots(cfg: &Config, kind: HarnessKind) -> Vec<PathBuf> {
    if let Some(paths) = cfg.logs.get(kind.name()) {
        return paths.clone();
    }
    let (var, base, suffix) = match kind {
        HarnessKind::ClaudeCode => ("CLAUDE_CONFIG_DIR", ".claude", "projects"),
        HarnessKind::Codex => ("CODEX_HOME", ".codex", "sessions"),
        HarnessKind::GeminiCli => ("GEMINI_CLI_HOME", ".gemini", "tmp"),
        HarnessKind::OpenCode => ("XDG_DATA_HOME", ".local/share", "opencode/opencode.db"),
    };
    env::var_os(var)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|p| !p.is_empty())
                .map(|p| PathBuf::from(p).join(base))
        })
        .map(|root| root.join(suffix))
        .into_iter()
        .collect()
}

pub fn accepts(kind: HarnessKind, path: &Path, custom: bool) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    // Codex compresses inactive rollouts in place.
    let name = match kind {
        HarnessKind::Codex => name.strip_suffix(".zst").unwrap_or(name),
        _ => name,
    };
    let dirs: Vec<_> = path
        .ancestors()
        .skip(1)
        .take(4)
        .filter_map(|p| p.file_name()?.to_str())
        .collect();
    match kind {
        HarnessKind::ClaudeCode => {
            name.ends_with(".jsonl")
                && (custom
                    || matches!(
                        dirs.as_slice(),
                        [_, "projects", ..] | ["subagents", _, _, "projects"]
                    ))
        }
        HarnessKind::Codex => {
            let digits = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
            name.starts_with("rollout-")
                && name.ends_with(".jsonl")
                && (custom
                    || matches!(dirs.as_slice(),[day,month,year,"sessions"] if digits(day,2)&&digits(month,2)&&digits(year,4)))
        }
        HarnessKind::GeminiCli => {
            name.starts_with("session-")
                && (name.ends_with(".jsonl") || name.ends_with(".json"))
                && (custom || matches!(dirs.as_slice(), ["chats", _, "tmp", ..]))
        }
        HarnessKind::OpenCode => name.ends_with(".db"),
    }
}
