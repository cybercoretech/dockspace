//! Every real Docker interaction shells out to the actual `docker` CLI —
//! same philosophy as cyberfleet's `git_ops.rs`: get exact behavior parity
//! (auth, output, exit codes) with what you'd get running it yourself,
//! instead of reimplementing Docker Engine API semantics against a crate
//! that has to keep up with every daemon version.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

/// A `docker compose ps` on one wedged stack (a hung daemon call, a stuck
/// registry lookup) used to block that request's task forever, with no
/// way out short of restarting the whole service — that's what actually
/// happened once already (2026-09-11). Every status-checking command gets
/// a hard ceiling instead.
const PS_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, serde::Serialize, PartialEq)]
pub enum StackStatus {
    Running,
    Partial,
    Stopped,
    /// `docker compose ps` itself failed (daemon unreachable, permission
    /// denied, etc.) — distinct from "stopped" so the UI can say so
    /// instead of quietly lying about container state.
    Unknown,
}

#[derive(Clone)]
pub struct ContainerState {
    pub service: String,
    pub state: String,
    /// Docker's container name — what `/api/container/:name/*` takes.
    pub name: String,
}

/// Every running container on the host, from a single `docker ps`. This
/// replaced one `docker compose ps` per stack per refresh, which kept
/// several CPU cores busy once there were dozens of stacks. Like `compose
/// ps`, it leaves out exited containers.
pub async fn snapshot() -> Result<Snapshot, String> {
    const FORMAT: &str = "{{.Names}}\t{{.State}}\t{{.Label \"com.docker.compose.service\"}}\t{{.Label \"com.docker.compose.oneoff\"}}\t{{.Label \"com.docker.compose.project.config_files\"}}";
    let mut cmd = Command::new("docker");
    cmd.args(["ps", "--no-trunc", "--filter"])
        .arg("label=com.docker.compose.project")
        .args(["--format", FORMAT])
        // Without this a timed-out call would leave its process running.
        .kill_on_drop(true);

    let out = match tokio::time::timeout(PS_TIMEOUT, cmd.output()).await {
        Ok(result) => result.map_err(|e| e.to_string())?,
        Err(_) => {
            return Err(format!(
                "timed out after {PS_TIMEOUT:?} waiting on docker ps"
            ))
        }
    };
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(parse_snapshot(&String::from_utf8_lossy(&out.stdout)))
}

/// Running containers grouped by the compose file that started them.
pub type Snapshot = HashMap<PathBuf, Vec<ContainerState>>;

/// Parses `snapshot`'s tab-separated rows: name, state, service, one-off
/// flag, and the comma-separated compose files the project was started with.
fn parse_snapshot(text: &str) -> Snapshot {
    let mut by_file = Snapshot::new();
    for line in text.lines() {
        let mut cols = line.splitn(5, '\t');
        let (Some(name), Some(state), Some(service), Some(oneoff), Some(files)) = (
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
        ) else {
            continue;
        };
        if oneoff == "True" {
            continue; // `docker compose run` leftovers; `compose ps` hides them too
        }
        for file in files.split(',').filter(|f| !f.is_empty()) {
            by_file
                .entry(real_path(Path::new(file)))
                .or_default()
                .push(ContainerState {
                    service: service.to_string(),
                    state: state.to_string(),
                    name: name.to_string(),
                });
        }
    }
    by_file
}

/// Resolves symlinks so a stack started through one still matches.
fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// One stack's slice of a snapshot, in the shape `derive_status` takes.
pub fn containers_for(
    snapshot: &Result<Snapshot, String>,
    compose_path: &Path,
) -> Result<Vec<ContainerState>, String> {
    match snapshot {
        Ok(snap) => Ok(snap
            .get(&real_path(compose_path))
            .cloned()
            .unwrap_or_default()),
        Err(e) => Err(e.clone()),
    }
}

pub fn derive_status(containers: &Result<Vec<ContainerState>, String>) -> StackStatus {
    match containers {
        Err(_) => StackStatus::Unknown,
        Ok(c) if c.is_empty() => StackStatus::Stopped,
        Ok(c) => {
            let running = c.iter().filter(|s| s.state == "running").count();
            if running == 0 {
                StackStatus::Stopped
            } else if running < c.len() {
                StackStatus::Partial
            } else {
                StackStatus::Running
            }
        }
    }
}

/// `docker compose -f <path> {up -d | down | restart}`. Runs async so an
/// axum handler awaiting this never blocks the rest of the server —
/// cassandra/nextcloud/solr can all take a while on first boot.
pub async fn action(compose_path: &Path, action: &str) -> (bool, String) {
    let mut cmd = Command::new("docker");
    cmd.arg("compose").arg("-f").arg(compose_path);
    match action {
        "up" => {
            cmd.arg("up").arg("-d");
        }
        "down" => {
            cmd.arg("down");
        }
        "restart" => {
            cmd.arg("restart");
        }
        _ => return (false, format!("unknown action '{action}'")),
    }
    cmd.stdin(Stdio::null());

    match cmd.output().await {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), text)
        }
        Err(e) => (false, e.to_string()),
    }
}

/// `docker compose -f <path> logs --tail <n>` — a snapshot, not a live
/// stream. Good enough for v1; a real tail (SSE) is a natural next step.
pub async fn logs(compose_path: &Path, tail: u32) -> String {
    let out = Command::new("docker")
        .arg("compose")
        .arg("-f")
        .arg(compose_path)
        .arg("logs")
        .arg("--tail")
        .arg(tail.to_string())
        .arg("--no-color")
        .output()
        .await;
    match out {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            text
        }
        Err(e) => format!("error running docker compose logs: {e}"),
    }
}

/// Streams `docker compose -f <path> logs -f --tail <n>` line by line over
/// an mpsc channel, matching sencho's "aggregated log stream" — the live
/// counterpart to the manual-refresh `logs()` above. The child is killed
/// when the receiving end (the browser's SSE connection) goes away, since
/// dropping the `Child` in the spawned task's scope runs its `Drop`... in
/// practice we rely on the reader loop ending when the pipe closes, plus an
/// explicit `kill_on_drop` so a disconnected client doesn't leak a tailing
/// process forever.
pub fn logs_stream(compose_path: &Path, tail: u32) -> tokio::sync::mpsc::Receiver<String> {
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(256);
    let compose_path = compose_path.to_path_buf();
    tokio::spawn(async move {
        let mut cmd = Command::new("docker");
        cmd.arg("compose")
            .arg("-f")
            .arg(&compose_path)
            .arg("logs")
            .arg("-f")
            .arg("--tail")
            .arg(tail.to_string())
            .arg("--no-color")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(format!("error starting log stream: {e}")).await;
                return;
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let tx2 = tx.clone();
        let stderr_task = tokio::spawn(async move {
            if let Some(stderr) = stderr {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if tx2.send(line).await.is_err() {
                        break;
                    }
                }
            }
        });

        if let Some(stdout) = stdout {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        }
        let _ = stderr_task.await;
        let _ = child.wait().await;
    });
    rx
}

/// Compose Doctor — sencho's "preflight validation" before a save actually
/// lands. Writes the candidate content to a sibling temp file and asks
/// `docker compose config` to fully resolve it (interpolation, includes,
/// merges) without touching the real file or starting anything.
pub async fn validate_compose(compose_path: &Path, content: &str) -> Result<(), String> {
    let dir = compose_path.parent().unwrap_or_else(|| Path::new("."));
    let tmp_name = format!(".dockspace-validate-{}.yaml", std::process::id());
    let tmp_path = dir.join(&tmp_name);

    if let Err(e) = std::fs::write(&tmp_path, content) {
        return Err(format!("couldn't write temp file for validation: {e}"));
    }

    let out = Command::new("docker")
        .arg("compose")
        .arg("-f")
        .arg(&tmp_path)
        .arg("config")
        .arg("--quiet")
        .output()
        .await;

    let _ = std::fs::remove_file(&tmp_path);

    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[derive(serde::Serialize)]
pub struct ImageInfo {
    pub id: String,
    pub repo_tag: String,
    pub size: String,
    pub created: String,
}

#[derive(serde::Serialize)]
pub struct VolumeInfo {
    pub name: String,
    pub driver: String,
}

#[derive(serde::Serialize)]
pub struct NetworkInfo {
    pub name: String,
    pub driver: String,
    pub scope: String,
}

/// `docker images --format json` — one line of JSON per image, same
/// resources sencho's "Resources view for images, volumes, and networks"
/// lists, minus the per-image CVE scan (that needs a scanner like Trivy,
/// out of scope for this pass).
pub async fn list_images() -> Result<Vec<ImageInfo>, String> {
    let out = Command::new("docker")
        .arg("images")
        .arg("--format")
        .arg("{{json .}}")
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut result = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            let repo = v
                .get("Repository")
                .and_then(|s| s.as_str())
                .unwrap_or("<none>");
            let tag = v.get("Tag").and_then(|s| s.as_str()).unwrap_or("<none>");
            result.push(ImageInfo {
                id: v
                    .get("ID")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                repo_tag: format!("{repo}:{tag}"),
                size: v
                    .get("Size")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                created: v
                    .get("CreatedSince")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    Ok(result)
}

pub async fn list_volumes() -> Result<Vec<VolumeInfo>, String> {
    let out = Command::new("docker")
        .arg("volume")
        .arg("ls")
        .arg("--format")
        .arg("{{json .}}")
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut result = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            result.push(VolumeInfo {
                name: v
                    .get("Name")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                driver: v
                    .get("Driver")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    Ok(result)
}

pub async fn list_networks() -> Result<Vec<NetworkInfo>, String> {
    let out = Command::new("docker")
        .arg("network")
        .arg("ls")
        .arg("--format")
        .arg("{{json .}}")
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut result = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            result.push(NetworkInfo {
                name: v
                    .get("Name")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                driver: v
                    .get("Driver")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                scope: v
                    .get("Scope")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    Ok(result)
}

#[derive(serde::Serialize)]
pub struct ContainerInfo {
    pub name: String,
    pub image: String,
    pub status: String,
    /// "healthy" / "unhealthy" / "starting" / "none" — parsed out of
    /// `Status` since `docker ps` doesn't expose a separate health field.
    pub health: String,
    pub state: String,
}

/// Every container on the host, running or not — the full inventory a
/// health grid needs, distinct from `ps()` above which is scoped to one
/// compose stack's own services.
pub async fn list_all_containers() -> Result<Vec<ContainerInfo>, String> {
    let out = Command::new("docker")
        .arg("ps")
        .arg("-a")
        .arg("--format")
        .arg("{{json .}}")
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let mut result = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            let status = v
                .get("Status")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            let health = if status.contains("(healthy)") {
                "healthy"
            } else if status.contains("(unhealthy)") {
                "unhealthy"
            } else if status.contains("health: starting") {
                "starting"
            } else {
                "none"
            }
            .to_string();
            result.push(ContainerInfo {
                name: v
                    .get("Names")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                image: v
                    .get("Image")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                state: v
                    .get("State")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string(),
                status,
                health,
            });
        }
    }
    Ok(result)
}

/// System-wide zombie/defunct process count — pure `/proc` reading, no
/// docker or elevated privilege needed, but it's the "ghost processes"
/// half of the same telemetry section.
pub fn zombie_count() -> usize {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let is_pid_dir = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()));
        if !is_pid_dir {
            continue;
        }
        // stat's format is "pid (comm) state ..." — comm itself can
        // contain spaces or parens, so split on the LAST ')' rather than
        // on whitespace, then the very next field is the state letter.
        if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) {
            if let Some(idx) = stat.rfind(')') {
                if stat[idx + 1..].trim_start().starts_with('Z') {
                    count += 1;
                }
            }
        }
    }
    count
}

/// docker-proxy processes running right now. Each published port
/// typically costs one for IPv4 and one for IPv6, so this tracks roughly
/// 2× the currently-published port count — a number that doesn't settle
/// back down after stacks stop is what an orphaned socket looks like in
/// practice, which is why the API hands back the raw count for the
/// caller to compare against currently-running containers rather than
/// asserting "orphaned" itself.
pub async fn docker_proxy_count() -> usize {
    match Command::new("pgrep")
        .arg("-c")
        .arg("-x")
        .arg("docker-proxy")
        .output()
        .await
    {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse()
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// `docker {start,stop,restart} <name>` — a single container by name,
/// distinct from `action()` above which operates on a whole compose
/// stack. Needed because the Container Health Grid shows every container
/// on the host, most of which (sencho, vault, the deploy stack) aren't
/// stacks dockspace itself scans.
pub async fn container_action(name: &str, action: &str) -> (bool, String) {
    let verb = match action {
        "start" => "start",
        "stop" => "stop",
        "restart" => "restart",
        _ => return (false, format!("unknown action '{action}'")),
    };
    match Command::new("docker").arg(verb).arg(name).output().await {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), text)
        }
        Err(e) => (false, e.to_string()),
    }
}

/// `docker logs --tail <n> <name>` for one container by name.
pub async fn container_logs(name: &str, tail: u32) -> String {
    let out = Command::new("docker")
        .arg("logs")
        .arg("--tail")
        .arg(tail.to_string())
        .arg(name)
        .output()
        .await;
    match out {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            text
        }
        Err(e) => format!("error running docker logs: {e}"),
    }
}

/// `docker {image,volume,network,system} prune -f` — sencho's "scoped
/// prune actions". `kind` is one of "images" / "volumes" / "networks" /
/// "all" (the last being a full `system prune -f`, unused volumes still
/// excluded unless the caller passes `--volumes` — deliberately not wired
/// here since dropping a volume is destructive and should stay an explicit,
/// separate click).
pub async fn prune(kind: &str) -> (bool, String) {
    let mut cmd = Command::new("docker");
    match kind {
        "images" => {
            cmd.arg("image").arg("prune").arg("-f").arg("-a");
        }
        "volumes" => {
            cmd.arg("volume").arg("prune").arg("-f");
        }
        "networks" => {
            cmd.arg("network").arg("prune").arg("-f");
        }
        "all" => {
            cmd.arg("system").arg("prune").arg("-f");
        }
        _ => return (false, format!("unknown prune target '{kind}'")),
    }
    match cmd.output().await {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), text)
        }
        Err(e) => (false, e.to_string()),
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    const PS: &str = "nc_app\trunning\tapp\tFalse\t/c/services/nextcloud/compose.yaml\n\
        nc_db\tpaused\tdb\tFalse\t/c/services/nextcloud/compose.yaml\n\
        nc_run\trunning\tapp\tTrue\t/c/services/nextcloud/compose.yaml\n\
        pg\trunning\tpostgres\tFalse\t/c/dev/pg/compose.yaml,/c/dev/pg/compose.override.yaml\n";

    fn names(snap: Snapshot, path: &str) -> Vec<String> {
        containers_for(&Ok(snap), Path::new(path))
            .unwrap()
            .into_iter()
            .map(|c| format!("{}/{}/{}", c.name, c.service, c.state))
            .collect()
    }

    #[test]
    fn groups_containers_by_compose_file_without_one_off_runs() {
        assert_eq!(
            names(parse_snapshot(PS), "/c/services/nextcloud/compose.yaml"),
            ["nc_app/app/running", "nc_db/db/paused"]
        );
    }

    #[test]
    fn finds_a_stack_started_with_an_override_file() {
        assert_eq!(
            names(parse_snapshot(PS), "/c/dev/pg/compose.yaml"),
            ["pg/postgres/running"]
        );
    }

    #[test]
    fn a_stack_with_no_containers_is_stopped() {
        let snap = Ok(parse_snapshot(PS));
        let status = derive_status(&containers_for(&snap, Path::new("/c/x/compose.yaml")));
        assert!(status == StackStatus::Stopped);
    }

    #[test]
    fn a_failed_docker_call_is_unknown_not_stopped() {
        let snap = Err("daemon unreachable".to_string());
        let status = derive_status(&containers_for(&snap, Path::new("/c/x/compose.yaml")));
        assert!(status == StackStatus::Unknown);
    }
}
