use crate::externals::container::{docker, docker_ok, ensure_image, is_running};
use crate::externals::sandbox_janitor::take_notice;
use crate::types::conversation::ToolResultData;
use crate::types::media::{Image, MessageImage, OutgoingFile};
use re_framework::Timestamp;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;

pub(crate) const WORKER_REPO: &str = "bot-worker";
pub(crate) const WORKER_PREFIX: &str = "botwork-";
pub(crate) const SPEC_LABEL: &str = "bot.worker.spec";
const WORKER_BUILD_CONTEXT: &str = "/app/worker";
const GPU_DEVICE: &str = "/dev/dri/renderD128";

static IMAGE_BUILD: Mutex<()> = Mutex::const_new(());
static WORKER_LOCKS: LazyLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(Default::default);

fn worker_lock(name: &str) -> Arc<Mutex<()>> {
    let mut locks = WORKER_LOCKS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(locks.entry(name.to_string()).or_default())
}

fn worker_name(conversation_id: &str) -> String {
    let safe: String = conversation_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    format!("{WORKER_PREFIX}{safe}")
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn worker_tag(dockerfile: &[u8], month: &str) -> String {
    let mut input = dockerfile.to_vec();
    input.extend_from_slice(month.as_bytes());
    format!("{:016x}", fnv1a(&input))
}

pub(crate) fn worker_image() -> String {
    let dockerfile = std::fs::read(format!("{WORKER_BUILD_CONTEXT}/Dockerfile")).unwrap_or_default();
    let month = Timestamp::now().strftime("%Y-%m").to_string();
    format!("{WORKER_REPO}:{}", worker_tag(&dockerfile, &month))
}

fn gpu_enabled(conversation_id: &str) -> bool {
    crate::configuration::sandbox::GPU_CONVERSATIONS.contains(&conversation_id)
        && std::path::Path::new(GPU_DEVICE).exists()
}

fn worker_spec(image: &str, gpu: bool) -> String {
    format!("{image} gpu={gpu}")
}

pub(crate) fn spec_has_gpu(spec: &str) -> bool {
    spec.ends_with(" gpu=true")
}

enum WorkerState {
    Missing,
    Running,
    Stopped { spec: String },
}

async fn worker_state(name: &str) -> WorkerState {
    let format = format!("{{{{.State.Running}}}}|{{{{index .Config.Labels \"{SPEC_LABEL}\"}}}}");
    match docker(&["inspect", "-f", &format, name]).await {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            match text.split_once('|') {
                Some(("true", _)) => WorkerState::Running,
                Some((_, spec)) => WorkerState::Stopped { spec: spec.to_string() },
                None => WorkerState::Stopped { spec: String::new() },
            }
        }
        _ => WorkerState::Missing,
    }
}

async fn ensure_worker(conversation_id: &str) -> Result<String, String> {
    let name = worker_name(conversation_id);
    let gpu = gpu_enabled(conversation_id);
    let lock = worker_lock(&name);
    let _guard = lock.lock().await;
    match worker_state(&name).await {
        WorkerState::Running => return Ok(name),
        WorkerState::Stopped { spec } if spec == worker_spec(&worker_image(), gpu) => {
            if docker_ok(&["start", &name]).await.is_ok() {
                return Ok(name);
            }
            let _ = docker(&["rm", "-f", &name]).await;
        }
        WorkerState::Stopped { .. } => {
            let _ = docker(&["rm", "-f", &name]).await;
        }
        WorkerState::Missing => {}
    }
    spawn_worker(&name, gpu).await?;
    Ok(name)
}

pub(crate) async fn ensure_worker_image() -> Result<(), String> {
    let _guard = IMAGE_BUILD.lock().await;
    ensure_image(&worker_image(), WORKER_BUILD_CONTEXT, true).await
}

const KEY_DEST: &str = "/root/.ssh/id_ed25519";

struct GitAuth {
    key_path: &'static str,
    token: String,
    name: &'static str,
    email: &'static str,
}

pub(crate) fn gh_token() -> String {
    use crate::configuration::git;
    if git::GH_TOKEN_PATH.is_empty() {
        return String::new();
    }
    std::fs::read_to_string(git::GH_TOKEN_PATH)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn git_auth() -> Option<GitAuth> {
    use crate::configuration::git;
    (!git::SSH_KEY_PATH.is_empty()).then_some(GitAuth {
        key_path: git::SSH_KEY_PATH,
        token: gh_token(),
        name: git::NAME,
        email: git::EMAIL,
    })
}

impl GitAuth {
    fn run_env(&self) -> Vec<String> {
        let mut env = vec![
            format!("GIT_AUTHOR_NAME={}", self.name),
            format!("GIT_AUTHOR_EMAIL={}", self.email),
            format!("GIT_COMMITTER_NAME={}", self.name),
            format!("GIT_COMMITTER_EMAIL={}", self.email),
            format!("GIT_SSH_COMMAND=ssh -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new -i {KEY_DEST}"),
        ];
        if !self.token.is_empty() {
            env.push(format!("GH_TOKEN={}", self.token));
        }
        env.into_iter().flat_map(|e| ["-e".to_string(), e]).collect()
    }
}

async fn configure_git_auth(name: &str, g: &GitAuth) -> Result<(), String> {
    let key_into = format!("{name}:{KEY_DEST}");
    docker_ok(&["exec", name, "mkdir", "-p", "/root/.ssh"]).await?;
    docker_ok(&["exec", name, "chmod", "700", "/root/.ssh"]).await?;
    docker_ok(&["cp", g.key_path, &key_into]).await?;
    docker_ok(&["exec", name, "chown", "root:root", KEY_DEST]).await?;
    docker_ok(&["exec", name, "chmod", "600", KEY_DEST]).await?;
    docker_ok(&["exec", name, "git", "config", "--global", "user.name", g.name]).await?;
    docker_ok(&["exec", name, "git", "config", "--global", "user.email", g.email]).await?;
    if !g.token.is_empty() {
        let _ = docker(&["exec", name, "gh", "auth", "setup-git"]).await;
    }
    Ok(())
}

async fn spawn_worker(name: &str, gpu: bool) -> Result<(), String> {
    ensure_worker_image().await?;
    let image = worker_image();
    let git = git_auth();

    let mut args: Vec<String> = [
        "run", "-d", "--init", "--name", name,
        "--memory", "8g", "--cpus", "6", "--pids-limit", "512",
        "--security-opt", "no-new-privileges",
        "--log-opt", "max-size=10m", "--log-opt", "max-file=2",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    args.extend(["--label".to_string(), format!("{SPEC_LABEL}={}", worker_spec(&image, gpu))]);
    if gpu {
        args.extend(["--device".to_string(), GPU_DEVICE.to_string()]);
    }
    if let Some(g) = &git {
        args.extend(g.run_env());
    }
    args.extend([image, "sleep".to_string(), "infinity".to_string()]);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

    let out = docker(&arg_refs).await?;
    if !out.status.success() && !is_running(name).await {
        return Err(format!(
            "could not start sandbox: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    if let Some(g) = &git {
        if let Err(e) = configure_git_auth(name, g).await {
            eprintln!("[worker] git auth setup failed for {name} (sandbox usable, unauthenticated): {e}");
        }
    }
    Ok(())
}

pub(crate) const ACTUAL_MAX: usize = 20_000;
pub(crate) const SIMPLIFIED_MAX: usize = 2_000;

pub(crate) fn clip_to(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let head: String = s.chars().take(max).collect();
        format!("{head}\n…[output truncated]")
    } else {
        s.to_string()
    }
}

pub async fn run_bash(conversation_id: &str, command: &str) -> Result<ToolResultData, String> {
    let name = ensure_worker(conversation_id).await?;

    let out = docker(&["exec", &name, "bash", "-c", command]).await?;
    let stdout = clip_to(&String::from_utf8_lossy(&out.stdout), ACTUAL_MAX);
    let stderr = clip_to(&String::from_utf8_lossy(&out.stderr), ACTUAL_MAX);
    let code = out.status.code().unwrap_or(-1);

    let body = format!("exit code: {code}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}");
    let body = match take_notice(&name) {
        Some(notice) => format!("{body}\n--- sandbox notice ---\n{notice}"),
        None => body,
    };
    let simplified = clip_to(&body, SIMPLIFIED_MAX);
    Ok(ToolResultData::text(body, simplified))
}

pub async fn pull_image(conversation_id: &str, path: &str) -> Result<MessageImage, String> {
    let name = ensure_worker(conversation_id).await?;

    let out = docker(&["exec", &name, "cat", "--", path]).await?;
    if !out.status.success() {
        return Err(format!(
            "could not read '{path}': {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let bytes = out.stdout;
    let format = image::guess_format(&bytes)
        .map_err(|_| format!("'{path}' is not a valid image (expected PNG, JPEG, GIF, or WebP)"))?;
    let image = Image {
        bytes: Arc::new(bytes),
        mime: format.to_mime_type().to_string(),
    };
    Ok(MessageImage::Hydrated(image).downscaled())
}

pub async fn pull_file(
    conversation_id: &str,
    path: &str,
    max_bytes: usize,
) -> Result<OutgoingFile, String> {
    let name = ensure_worker(conversation_id).await?;

    let out = docker(&["exec", &name, "cat", "--", path]).await?;
    if !out.status.success() {
        return Err(format!(
            "could not read '{path}': {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let bytes = out.stdout;
    if bytes.is_empty() {
        return Err(format!("'{path}' is empty — nothing to attach"));
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "'{path}' is {} bytes, over the {max_bytes}-byte attachment limit",
            bytes.len()
        ));
    }

    let filename = path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("attachment")
        .to_string();
    Ok(OutgoingFile { filename, bytes })
}

pub async fn read_file(conversation_id: &str, path: &str) -> Result<String, String> {
    let name = ensure_worker(conversation_id).await?;

    let out = docker(&["exec", &name, "cat", "--", path]).await?;
    if !out.status.success() {
        return Err(format!(
            "could not read '{path}': {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub async fn write_file(conversation_id: &str, path: &str, content: &str) -> Result<(), String> {
    let name = ensure_worker(conversation_id).await?;

    let mut child = Command::new("docker")
        .args(["exec", "-i", &name, "tee", "--", path])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to invoke docker: {e}"))?;

    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(content.as_bytes())
        .await
        .map_err(|e| format!("failed to stream '{path}' to sandbox: {e}"))?;

    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("failed to write '{path}': {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "could not write '{path}': {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub async fn reset_bash(conversation_id: &str) -> Result<ToolResultData, String> {
    let name = worker_name(conversation_id);
    let lock = worker_lock(&name);
    let _guard = lock.lock().await;
    let _ = docker(&["rm", "-f", &name]).await;
    let msg = "Sandbox reset — a fresh environment starts on the next command.".to_string();
    Ok(ToolResultData::text(msg.clone(), msg))
}

#[cfg(test)]
mod tests {
    use super::{spec_has_gpu, worker_spec, worker_tag};

    #[test]
    fn the_image_tag_changes_with_the_dockerfile_and_the_month() {
        let base = worker_tag(b"FROM debian:trixie-slim", "2027-01");
        assert_eq!(base, worker_tag(b"FROM debian:trixie-slim", "2027-01"));
        assert_ne!(base, worker_tag(b"FROM debian:trixie-slim\nRUN true", "2027-01"));
        assert_ne!(base, worker_tag(b"FROM debian:trixie-slim", "2027-02"));
        assert_eq!(base.len(), 16);
    }

    #[test]
    fn the_spec_records_gpu_access() {
        assert!(spec_has_gpu(&worker_spec("bot-worker:abc", true)));
        assert!(!spec_has_gpu(&worker_spec("bot-worker:abc", false)));
        assert!(!spec_has_gpu(""));
    }
}
