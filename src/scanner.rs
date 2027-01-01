//! Finds compose stacks under a root directory (default `~/Containers`) and
//! pulls each one's declared services/ports straight out of its YAML —
//! no hand-maintained registry to go stale, unlike a README table.

use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Card details from a compose file's optional top-level `x-dockspace`
/// block. Docker Compose ignores `x-` keys, so this never affects the stack.
#[derive(Clone, Default, Debug, PartialEq, Serialize)]
pub struct StackInfo {
    pub about: Option<String>,
    pub docs: Option<String>,
    pub source: Option<String>,
    pub open: Vec<OpenLink>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OpenLink {
    pub label: String,
    pub url: String,
}

#[derive(Clone, Serialize)]
pub struct Stack {
    /// Path relative to the scan root, e.g. "services/vault" — also this
    /// stack's URL-safe identifier once `/` is swapped for `--` (see
    /// `encode_name`/`decode_name`).
    pub name: String,
    pub abs_path: PathBuf,
    pub compose_file: String,
    pub services: Vec<String>,
    pub ports: Vec<String>,
    pub info: StackInfo,
    /// Whether the stack folder has a `README.md` to show as its guide.
    pub has_guide: bool,
}

/// The file in a stack's folder that is shown as its guide.
pub const GUIDE_FILE: &str = "README.md";

pub fn default_root() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join("Containers")
}

/// Walks `root` looking for `compose.yaml`/`compose.yml`/`docker-compose.yml`
/// — the first match per directory wins, mirroring `docker compose`'s own
/// file-discovery order. Skips `.git` and any dir starting with `.`.
pub fn scan(root: &Path) -> Vec<Stack> {
    const CANDIDATES: &[&str] = &[
        "compose.yaml",
        "compose.yml",
        "docker-compose.yml",
        "docker-compose.yaml",
    ];
    let mut stacks = Vec::new();

    for entry in WalkDir::new(root)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| {
            e.file_name()
                .to_str()
                .map(|n| !n.starts_with('.'))
                .unwrap_or(true)
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
    {
        for candidate in CANDIDATES {
            let compose_path = entry.path().join(candidate);
            if compose_path.is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.is_empty() {
                    continue; // don't treat the root itself as a stack
                }
                let (services, ports, info) = parse_compose(&compose_path);
                stacks.push(Stack {
                    name: rel,
                    abs_path: entry.path().to_path_buf(),
                    compose_file: candidate.to_string(),
                    services,
                    ports,
                    info,
                    has_guide: entry.path().join(GUIDE_FILE).is_file(),
                });
                break;
            }
        }
    }

    stacks.sort_by(|a, b| a.name.cmp(&b.name));
    stacks
}

fn parse_compose(path: &Path) -> (Vec<String>, Vec<String>, StackInfo) {
    let mut services = Vec::new();
    let mut ports = Vec::new();

    let Ok(content) = fs::read_to_string(path) else {
        return (services, ports, StackInfo::default());
    };
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(&content) else {
        return (services, ports, StackInfo::default());
    };

    if let Some(map) = value.get("services").and_then(|s| s.as_mapping()) {
        for (key, svc) in map {
            let Some(name) = key.as_str() else { continue };
            services.push(name.to_string());

            let Some(port_list) = svc.get("ports").and_then(|p| p.as_sequence()) else {
                continue;
            };
            for p in port_list {
                match p {
                    serde_yaml::Value::String(s) => ports.push(s.clone()),
                    serde_yaml::Value::Number(n) => ports.push(n.to_string()),
                    serde_yaml::Value::Mapping(m) => {
                        let target = m
                            .get(serde_yaml::Value::String("target".into()))
                            .map(scalar_to_string);
                        let published = m
                            .get(serde_yaml::Value::String("published".into()))
                            .map(scalar_to_string);
                        if let (Some(t), Some(pu)) = (target, published) {
                            ports.push(format!("{pu}:{t}"));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    (services, ports, parse_info(&value))
}

fn scalar_to_string(v: &serde_yaml::Value) -> String {
    match v {
        serde_yaml::Value::String(s) => s.clone(),
        serde_yaml::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// Stack names contain `/` (e.g. "services/vault") — axum path params can't
/// hold that cleanly, so URLs use this reversible `--` encoding instead of
/// a multi-segment wildcard route.
pub fn encode_name(name: &str) -> String {
    name.replace('/', "--")
}

pub fn decode_name(encoded: &str) -> String {
    encoded.replace("--", "/")
}

fn parse_info(value: &serde_yaml::Value) -> StackInfo {
    let Some(block) = value.get("x-dockspace") else {
        return StackInfo::default();
    };
    let text =
        |v: &serde_yaml::Value, key: &str| v.get(key).and_then(|s| s.as_str()).map(str::to_string);
    let link = |v: &serde_yaml::Value, key: &str| text(v, key).filter(|u| is_web_url(u));
    StackInfo {
        about: text(block, "about"),
        docs: link(block, "docs"),
        source: link(block, "source"),
        open: block
            .get("open")
            .and_then(|o| o.as_sequence())
            .into_iter()
            .flatten()
            .filter_map(|o| {
                Some(OpenLink {
                    label: text(o, "label").unwrap_or_else(|| "Open".into()),
                    url: link(o, "url")?,
                })
            })
            .collect(),
    }
}

/// Only plain web links may reach an `href`: no `javascript:`, no `file:`.
pub fn is_web_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>'))
}

#[cfg(test)]
mod info_tests {
    use super::*;

    fn info(yaml: &str) -> StackInfo {
        parse_info(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn reads_about_and_links() {
        let got = info(
            "services: {}\nx-dockspace:\n  about: A wiki\n  docs: https://d.example/\n  source: https://s.example/\n  open:\n    - label: Admin\n      url: http://localhost:20000/admin\n",
        );
        assert_eq!(got.about.as_deref(), Some("A wiki"));
        assert_eq!(got.docs.as_deref(), Some("https://d.example/"));
        assert_eq!(got.source.as_deref(), Some("https://s.example/"));
        assert_eq!(
            got.open,
            [OpenLink {
                label: "Admin".into(),
                url: "http://localhost:20000/admin".into()
            }]
        );
    }

    #[test]
    fn a_stack_without_the_block_has_no_details() {
        assert_eq!(info("services: {}"), StackInfo::default());
    }

    #[test]
    fn drops_links_that_are_not_web_links() {
        let got = info(
            "x-dockspace:\n  about: kept\n  docs: 'javascript:alert(1)'\n  open:\n    - label: Bad\n      url: 'file:///etc/passwd'\n",
        );
        assert_eq!(got.about.as_deref(), Some("kept"));
        assert_eq!(got.docs, None);
        assert!(got.open.is_empty());
    }

    #[test]
    fn web_url_check() {
        assert!(is_web_url("https://example.com/a?b=c#d"));
        assert!(is_web_url("http://localhost:20000"));
        for bad in [
            "",
            "//x.com",
            "JavaScript:alert(1)",
            "http://a b",
            "https://x\"y",
            "data:text/html,x",
        ] {
            assert!(!is_web_url(bad), "{bad:?}");
        }
    }

    #[test]
    fn scan_reports_whether_a_guide_exists() {
        let root = std::env::temp_dir().join(format!("dockspace-scan-{}", std::process::id()));
        for name in ["with", "without"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(
                root.join(name).join("compose.yaml"),
                "x-dockspace: {about: hi}\nservices: {}\n",
            )
            .unwrap();
        }
        fs::write(root.join("with/README.md"), "# hi").unwrap();
        let got: Vec<_> = scan(&root)
            .into_iter()
            .map(|s| (s.name, s.has_guide, s.info.about))
            .collect();
        fs::remove_dir_all(&root).unwrap();
        let hi = Some("hi".to_string());
        assert_eq!(
            got,
            [
                ("with".into(), true, hi.clone()),
                ("without".into(), false, hi)
            ]
        );
    }
}
