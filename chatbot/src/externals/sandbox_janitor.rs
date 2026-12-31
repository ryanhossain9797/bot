use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use re_framework::{SignedDuration, Timestamp};

use crate::externals::bash_container_external::{
    SPEC_LABEL, WORKER_PREFIX, WORKER_REPO, ensure_worker_image, spec_has_gpu, worker_image,
};
use crate::externals::container::docker;

const GIB: u64 = 1024 * 1024 * 1024;
const DISK_SOFT_LIMIT: u64 = 20 * GIB;
const DISK_HARD_LIMIT: u64 = 60 * GIB;
const GTT_SOFT_LIMIT: u64 = 32 * GIB;
const GTT_HARD_LIMIT: u64 = 44 * GIB;
const DEAD_SANDBOX_TTL: SignedDuration = SignedDuration::from_hours(24 * 30);

const GTT_INTERVAL: Duration = Duration::from_secs(30);
const DISK_EVERY: u32 = 20;
const DAILY_EVERY: u32 = 2880;

static NOTICES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

pub(crate) fn take_notice(container: &str) -> Option<String> {
    NOTICES.lock().ok()?.remove(container)
}

fn post_notice(container: &str, notice: String) {
    if let Ok(mut notices) = NOTICES.lock() {
        notices.insert(container.to_string(), notice);
    }
}

pub async fn run_sandbox_janitor() {
    let mut tick: u32 = 0;
    let mut interval = tokio::time::interval(GTT_INTERVAL);
    loop {
        interval.tick().await;
        check_gpu_memory().await;
        if tick % DISK_EVERY == 0 {
            check_disk_usage().await;
        }
        if tick % DAILY_EVERY == 0 {
            if tick > 0 {
                if let Err(e) = ensure_worker_image().await {
                    eprintln!("[janitor] sandbox image rebuild failed: {e}");
                }
            }
            remove_dead_sandboxes().await;
            prune_worker_images().await;
        }
        tick = tick.wrapping_add(1);
    }
}

async fn lines(args: &[&str]) -> Vec<String> {
    match docker(args).await {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

async fn running_sandboxes() -> Vec<(String, String)> {
    let format = format!("{{{{.Names}}}}|{{{{.Label \"{SPEC_LABEL}\"}}}}");
    let filter = format!("name=^{WORKER_PREFIX}");
    lines(&["ps", "--filter", &filter, "--format", &format])
        .await
        .into_iter()
        .filter_map(|line| {
            let (name, spec) = line.split_once('|')?;
            Some((name.to_string(), spec.to_string()))
        })
        .collect()
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

async fn check_disk_usage() {
    for (name, _) in running_sandboxes().await {
        let size = lines(&["container", "inspect", "--size", "-f", "{{.SizeRw}}", &name])
            .await
            .first()
            .and_then(|s| s.parse::<u64>().ok());
        let Some(size) = size else { continue };
        if size >= DISK_HARD_LIMIT {
            let _ = docker(&["rm", "-f", &name]).await;
            eprintln!("[janitor] reset {name}: sandbox disk use {} over the hard limit", gib(size));
            post_notice(&name, format!(
                "Your sandbox was reset because it used {} of disk, over the {} hard limit. Everything in it is gone; this is a fresh environment. Keep build outputs and downloads small and delete what you no longer need.",
                gib(size), gib(DISK_HARD_LIMIT)
            ));
        } else if size >= DISK_SOFT_LIMIT {
            post_notice(&name, format!(
                "Your sandbox is using {} of disk (soft limit {}, reset at {}). Delete build outputs (e.g. target/ directories), caches and downloads you no longer need.",
                gib(size), gib(DISK_SOFT_LIMIT), gib(DISK_HARD_LIMIT)
            ));
        }
    }
}

fn gtt_used() -> Option<u64> {
    std::fs::read_dir("/sys/class/drm").ok()?.flatten().find_map(|entry| {
        std::fs::read_to_string(entry.path().join("device/mem_info_gtt_used"))
            .ok()?
            .trim()
            .parse()
            .ok()
    })
}

async fn check_gpu_memory() {
    let Some(used) = gtt_used() else { return };
    if used < GTT_SOFT_LIMIT {
        return;
    }
    let gpu_sandboxes: Vec<String> = running_sandboxes()
        .await
        .into_iter()
        .filter(|(_, spec)| spec_has_gpu(spec))
        .map(|(name, _)| name)
        .collect();
    for name in gpu_sandboxes {
        if used >= GTT_HARD_LIMIT {
            let _ = docker(&["restart", "-t", "1", &name]).await;
            eprintln!("[janitor] restarted {name}: host GPU memory at {}", gib(used));
            post_notice(&name, format!(
                "Your sandbox was restarted because host GPU memory reached {} (limit {}); the GPU is shared with the model serving this chat. Running processes were stopped; your files are intact. Use less GPU memory (smaller resolution, fewer samples, or software Vulkan via VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json).",
                gib(used), gib(GTT_HARD_LIMIT)
            ));
        } else {
            post_notice(&name, format!(
                "Host GPU memory is at {} (your sandbox's processes are restarted at {}); the GPU is shared with the model serving this chat. Reduce GPU memory use.",
                gib(used), gib(GTT_HARD_LIMIT)
            ));
        }
    }
}

async fn remove_dead_sandboxes() {
    let filter = format!("name=^{WORKER_PREFIX}");
    let stopped = lines(&[
        "ps", "-a", "--filter", &filter, "--filter", "status=exited", "--filter", "status=dead",
        "--format", "{{.Names}}",
    ])
    .await;
    let now = Timestamp::now();
    for name in stopped {
        let finished = lines(&["inspect", "-f", "{{.State.FinishedAt}}", &name])
            .await
            .first()
            .and_then(|s| s.parse::<Timestamp>().ok());
        let expired = finished.is_some_and(|at| now.duration_since(at) > DEAD_SANDBOX_TTL);
        if expired {
            let _ = docker(&["rm", "-f", &name]).await;
            println!("[janitor] removed {name}: stopped for over 30 days");
        }
    }
}

async fn prune_worker_images() {
    let current = worker_image();
    for image in lines(&["images", WORKER_REPO, "--format", "{{.Repository}}:{{.Tag}}"]).await {
        if image != current && docker(&["rmi", &image]).await.is_ok_and(|o| o.status.success()) {
            println!("[janitor] removed unused sandbox image {image}");
        }
    }
}
