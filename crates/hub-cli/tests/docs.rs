//! Links between the pages lead somewhere, and the drawings are real ones.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
fn pages() -> Result<Vec<PathBuf>> {
    let mut all = vec![root().join("README.md"), root().join("benches/README.md")];
    for entry in fs::read_dir(root().join("docs"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "md") {
            all.push(path);
        }
    }
    Ok(all)
}
/// The text outside of code blocks.
fn prose(text: &str) -> String {
    let mut code = false;
    let mut out = String::new();
    for line in text.lines() {
        if line.starts_with("```") {
            code = !code;
        } else if !code {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}
/// Targets of `[text](target)`.
fn links(text: &str) -> Vec<String> {
    text.match_indices("](")
        .filter_map(|(at, _)| Some(text[at + 2..].split_once(')')?.0.to_owned()))
        .collect()
}
/// The names that GitHub gives to headings.
fn anchors(text: &str) -> BTreeSet<String> {
    prose(text)
        .lines()
        .filter(|l| l.starts_with('#'))
        .map(|l| {
            l.trim_start_matches('#')
                .trim()
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect()
        })
        .collect()
}
#[test]
fn links_lead_somewhere() -> Result<()> {
    let mut seen = 0;
    for page in pages()? {
        let text = fs::read_to_string(&page)?;
        for link in links(&prose(&text)) {
            if link.contains("://") || link.starts_with("mailto:") {
                continue;
            }
            seen += 1;
            let (path, anchor) = link.split_once('#').unwrap_or((&link, ""));
            let target = match path {
                "" => page.clone(),
                _ => page.parent().context("no folder")?.join(path),
            };
            ensure!(target.exists(), "{}: {link}", page.display());
            if !anchor.is_empty() {
                let known = anchors(&fs::read_to_string(&target)?);
                ensure!(known.contains(anchor), "{}: {link}", page.display());
            }
        }
    }
    assert!(seen > 30, "{seen}");
    Ok(())
}
#[test]
fn drawings_are_complete() -> Result<()> {
    let dir = root().join("docs/diagrams");
    let names = [
        "01-master-system-architecture",
        "02-high-level-overview",
        "03-lld-workspace-auth-sandbox",
        "04-lld-hybrid-handoff-engine",
        "05-lld-storage-telemetry-moli",
    ];
    let page = fs::read_to_string(root().join("docs/ARCHITECTURE.md"))?;
    assert!(!page.to_lowercase().contains("mermaid"));
    for name in names {
        assert!(page.contains(&format!("](diagrams/{name}.png)")), "{name}");
        let source = fs::read(dir.join(format!("src/{name}.excalidraw")))?;
        let scene: Value = serde_json::from_slice(&source)?;
        let all = scene["elements"].as_array().context("no elements")?;
        assert!(scene["type"] == "excalidraw" && all.len() > 30, "{name}");
        // Every arrow is tied to shapes that exist.
        let ids: BTreeSet<_> = all.iter().filter_map(|e| e["id"].as_str()).collect();
        for arrow in all.iter().filter(|e| e["type"] == "arrow") {
            for end in ["startBinding", "endBinding"] {
                let to = arrow[end]["elementId"].as_str().unwrap_or_default();
                assert!(ids.contains(to), "{name}: {} {end}", arrow["id"]);
            }
        }
        let file = fs::File::open(dir.join(format!("{name}.png")))?;
        let mut image = png::Decoder::new(std::io::BufReader::new(file)).read_info()?;
        let mut pixels = vec![0; image.output_buffer_size().context("too large")?];
        let info = image.next_frame(&mut pixels)?;
        assert!(
            info.width >= 2000 && info.height >= 1000,
            "{name}: {info:?}"
        );
        let used: BTreeSet<_> = pixels[..info.buffer_size()]
            .chunks_exact(info.color_type.samples())
            .step_by(97)
            .collect();
        assert!(used.len() > 50, "{name} has only {} colors", used.len());
    }
    assert_eq!(fs::read_dir(dir.join("src"))?.count(), names.len());
    Ok(())
}
