use std::process::Output;
use tokio::process::Command;

pub(crate) async fn docker(args: &[&str]) -> Result<Output, String> {
    Command::new("docker")
        .args(args)
        .output()
        .await
        .map_err(|e| format!("failed to invoke docker: {e}"))
}

pub(crate) async fn docker_ok(args: &[&str]) -> Result<(), String> {
    let out = docker(args).await?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

pub(crate) async fn is_running(name: &str) -> bool {
    match docker(&["inspect", "-f", "{{.State.Running}}", name]).await {
        Ok(out) => out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true",
        Err(_) => false,
    }
}

pub(crate) async fn ensure_image(image: &str, context: &str, pull: bool) -> Result<(), String> {
    let present = docker(&["image", "inspect", image])
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    if present {
        return Ok(());
    }
    let mut args = vec!["build", "-t", image];
    if pull {
        args.push("--pull");
    }
    args.push(context);
    let out = docker(&args).await?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "could not build image {image}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

pub(crate) async fn revive_if_present(name: &str) -> bool {
    match docker(&["inspect", "-f", "{{.State.Running}}", name]).await {
        Ok(out) if out.status.success() => {
            if String::from_utf8_lossy(&out.stdout).trim() == "true" {
                return true;
            }
            if docker(&["start", name]).await.map(|o| o.status.success()).unwrap_or(false) {
                return true;
            }
            let _ = docker(&["rm", "-f", name]).await;
            false
        }
        _ => false,
    }
}
