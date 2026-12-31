use std::collections::{HashMap, HashSet};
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
const SANDBOX_GTT_NOTABLE: u64 = GIB;
const SANDBOX_GTT_RESTART: u64 = 2 * GIB;
const DEAD_SANDBOX_TTL: SignedDuration = SignedDuration::from_hours(24 * 30);

const GPU_INTERVAL: Duration = Duration::from_secs(30);
const DISK_INTERVAL: Duration = Duration::from_secs(10 * 60);
const DAILY_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

static NOTICES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
static OVER_DISK_HARD_LIMIT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

pub(crate) fn take_notice(container: &str) -> Option<String> {
    NOTICES.lock().ok()?.remove(container)
}

fn post_notice(container: &str, notice: String) {
    if let Ok(mut notices) = NOTICES.lock() {
        notices.insert(container.to_string(), notice);
    }
}

pub async fn run_sandbox_janitor() {
    tokio::spawn(every(GPU_INTERVAL, check_gpu_memory));
    tokio::spawn(every(DISK_INTERVAL, check_disk_usage));
    let mut interval = tokio::time::interval(DAILY_INTERVAL);
    interval.tick().await;
    remove_dead_sandboxes().await;
    prune_worker_images().await;
    loop {
        interval.tick().await;
        if let Err(e) = ensure_worker_image().await {
            eprintln!("[janitor] sandbox image rebuild failed: {e}");
        }
        remove_dead_sandboxes().await;
        prune_worker_images().await;
    }
}

async fn every<F, Fut>(period: Duration, task: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        task().await;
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
    let running = running_sandboxes().await;
    let mut over_hard = HashSet::new();
    for (name, _) in &running {
        let size = lines(&["container", "inspect", "--size", "-f", "{{.SizeRw}}", name])
            .await
            .first()
            .and_then(|s| s.parse::<u64>().ok());
        let Some(size) = size else { continue };
        if size < DISK_SOFT_LIMIT {
            continue;
        }
        if size < DISK_HARD_LIMIT {
            post_notice(name, format!(
                "Your sandbox is using {} of disk (soft limit {}, reset at {}). Delete build outputs (e.g. target/ directories), caches and downloads you no longer need.",
                gib(size), gib(DISK_SOFT_LIMIT), gib(DISK_HARD_LIMIT)
            ));
            continue;
        }
        let already_warned = OVER_DISK_HARD_LIMIT.lock().is_ok_and(|set| set.contains(name));
        if already_warned {
            let _ = docker(&["rm", "-f", name]).await;
            eprintln!("[janitor] reset {name}: sandbox disk use {} over the hard limit", gib(size));
            post_notice(name, format!(
                "Your sandbox was reset because it stayed over the {} disk limit (it used {}). Everything in it is gone; this is a fresh environment. Keep build outputs and downloads small and delete what you no longer need.",
                gib(DISK_HARD_LIMIT), gib(size)
            ));
        } else {
            over_hard.insert(name.clone());
            post_notice(name, format!(
                "URGENT: your sandbox is using {} of disk, over the {} limit. Free space now (delete target/ directories, caches, downloads): if it is still over the limit in about 10 minutes, the sandbox will be reset and everything in it lost.",
                gib(size), gib(DISK_HARD_LIMIT)
            ));
        }
    }
    if let Ok(mut set) = OVER_DISK_HARD_LIMIT.lock() {
        *set = over_hard;
    }
}

fn host_gtt_used() -> Option<u64> {
    std::fs::read_dir("/sys/class/drm").ok()?.flatten().find_map(|entry| {
        std::fs::read_to_string(entry.path().join("device/mem_info_gtt_used"))
            .ok()?
            .trim()
            .parse()
            .ok()
    })
}

fn fdinfo_gtt_bytes(grep_output: &str) -> u64 {
    let mut client_by_file: HashMap<&str, &str> = HashMap::new();
    let mut gtt_by_file: HashMap<&str, u64> = HashMap::new();
    for line in grep_output.lines() {
        let Some((file, rest)) = line.split_once(':') else { continue };
        let Some((key, value)) = rest.split_once(':') else { continue };
        let value = value.trim();
        match key.trim() {
            "drm-client-id" => {
                client_by_file.insert(file, value);
            }
            "drm-memory-gtt" => {
                let mut parts = value.split_whitespace();
                let amount: u64 = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                let scale = match parts.next() {
                    Some("KiB") => 1024,
                    Some("MiB") => 1024 * 1024,
                    Some("GiB") => GIB,
                    _ => 1,
                };
                gtt_by_file.insert(file, amount.saturating_mul(scale));
            }
            _ => {}
        }
    }
    let mut seen_clients = HashSet::new();
    gtt_by_file
        .into_iter()
        .filter(|(file, _)| match client_by_file.get(file) {
            Some(client) => seen_clients.insert(*client),
            None => true,
        })
        .map(|(_, bytes)| bytes)
        .sum()
}

async fn sandbox_gtt_used(name: &str) -> u64 {
    let script = r#"grep -H -E "^drm-(client-id|memory-gtt):" /proc/[0-9]*/fdinfo/* 2>/dev/null"#;
    match docker(&["exec", name, "sh", "-c", script]).await {
        Ok(out) => fdinfo_gtt_bytes(&String::from_utf8_lossy(&out.stdout)),
        Err(_) => 0,
    }
}

async fn check_gpu_memory() {
    let Some(host_used) = host_gtt_used() else { return };
    if host_used < GTT_SOFT_LIMIT {
        return;
    }
    for (name, spec) in running_sandboxes().await {
        if !spec_has_gpu(&spec) {
            continue;
        }
        let own = sandbox_gtt_used(&name).await;
        if host_used >= GTT_HARD_LIMIT && own >= SANDBOX_GTT_RESTART {
            let _ = docker(&["restart", "-t", "1", &name]).await;
            eprintln!(
                "[janitor] restarted {name}: it held {} of GPU memory with the host at {}",
                gib(own),
                gib(host_used)
            );
            post_notice(&name, format!(
                "Your sandbox was restarted because it held {} of GPU memory while the host was at {} (limit {}); the GPU is shared with the model serving this chat. Running processes were stopped; your files are intact. Use less GPU memory (smaller resolution, fewer samples), or software Vulkan via VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json.",
                gib(own), gib(host_used), gib(GTT_HARD_LIMIT)
            ));
        } else if own >= SANDBOX_GTT_NOTABLE {
            post_notice(&name, format!(
                "Your sandbox holds {} of GPU memory and the host is at {} (processes holding over {} are stopped once the host reaches {}); the GPU is shared with the model serving this chat. Reduce GPU memory use.",
                gib(own), gib(host_used), gib(SANDBOX_GTT_RESTART), gib(GTT_HARD_LIMIT)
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

#[cfg(test)]
mod tests {
    use super::{GIB, fdinfo_gtt_bytes};

    #[test]
    fn gpu_memory_is_summed_per_client_not_per_file_descriptor() {
        let output = "\
/proc/10/fdinfo/7:drm-client-id:\t8360
/proc/10/fdinfo/7:drm-memory-gtt: \t1048576 KiB
/proc/10/fdinfo/9:drm-client-id:\t8360
/proc/10/fdinfo/9:drm-memory-gtt: \t1048576 KiB
/proc/11/fdinfo/4:drm-client-id:\t8361
/proc/11/fdinfo/4:drm-memory-gtt: \t512 MiB
";
        assert_eq!(fdinfo_gtt_bytes(output), GIB + GIB / 2);
        assert_eq!(fdinfo_gtt_bytes(""), 0);
    }
}
