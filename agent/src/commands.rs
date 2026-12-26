use log::{error, info};
use serde::Deserialize;
use std::io::Write;
use std::process::{Command, Stdio};

use crate::api::{ImageDeletion, ImageInfo};

#[derive(Debug, Deserialize)]
struct CrictlImages {
    #[serde(default)]
    images: Vec<CrictlImage>,
}

#[derive(Debug, Deserialize)]
struct CrictlImage {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "repoTags")]
    repo_tags: Vec<String>,
    #[serde(default)]
    size: serde_json::Value,
}

// No serde default here: an unexpected format must fail, not look like "nothing in use".
#[derive(Debug, Deserialize)]
struct CrictlContainers {
    containers: Vec<CrictlContainer>,
}

#[derive(Debug, Deserialize)]
struct CrictlContainer {
    #[serde(rename = "imageRef")]
    image_ref: String,
    image: CrictlContainerImage,
}

#[derive(Debug, Deserialize)]
struct CrictlContainerImage {
    image: String,
}

pub fn execute_list_image_command() -> Result<String, std::io::Error> {
    run_command("/usr/local/bin/crictl-images")
}

fn run_command(program: &str) -> Result<String, std::io::Error> {
    let output = Command::new(program).output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "{program} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub fn parse_images(output: &str) -> Vec<ImageInfo> {
    let parsed: CrictlImages = match serde_json::from_str(output) {
        Ok(parsed) => parsed,
        Err(e) => {
            error!("Failed to parse crictl images JSON: {}", e);
            return Vec::new();
        }
    };

    let now = chrono::Utc::now().to_rfc3339();
    let mut images = Vec::new();

    for image in parsed.images {
        let size = format_size(json_size_to_bytes(&image.size));
        let tags = if image.repo_tags.is_empty() {
            vec!["<none>:<none>".to_string()]
        } else {
            image.repo_tags
        };

        for repo_tag in tags {
            let (repository, tag) = split_repo_tag(&repo_tag);
            images.push(ImageInfo {
                repository,
                tag,
                digest: image.id.clone(),
                size: size.clone(),
                date: now.clone(),
            });
        }
    }

    images
}

/// Runs the deletions and returns the ones that are settled, to acknowledge.
/// Failed removals are left out, so the server sends them again.
pub fn execute_remove_images_command(
    deletions: Vec<ImageDeletion>,
) -> Result<Vec<ImageDeletion>, std::io::Error> {
    if deletions.is_empty() {
        return Ok(deletions);
    }

    let images = parse_images(&execute_list_image_command()?);
    let sandboxes = parse_sandbox_images(&run_command("/usr/local/bin/crictl-sandboxes")?)?;

    let mut digests: Vec<&str> = deletions.iter().map(|d| d.digest.as_str()).collect();
    digests.sort_unstable();
    digests.dedup();

    let mut failed: Vec<String> = Vec::new();
    for digest in digests {
        // Listed again for each image: a container may have started since the last removal.
        let result = run_command("/usr/local/bin/crictl-ps")
            .and_then(|output| parse_container_images(&output))
            .and_then(|containers| {
                match removal_blocker(digest, &images, &deletions, &containers, &sandboxes) {
                    Some(reason) => {
                        info!("Keeping image {}: {}", digest, reason);
                        Ok(())
                    }
                    None => remove_image(digest),
                }
            });
        if let Err(e) = result {
            error!("Failed to remove image {}: {}", digest, e);
            failed.push(digest.to_string());
        }
    }

    Ok(deletions
        .into_iter()
        .filter(|d| !failed.contains(&d.digest))
        .collect())
}

/// Why an image must stay on the node. containerd itself refuses nothing: it removes
/// images in use, and removing one tag removes every tag of the same image.
fn removal_blocker(
    digest: &str,
    images: &[ImageInfo],
    deletions: &[ImageDeletion],
    containers: &[String],
    sandboxes: &[String],
) -> Option<String> {
    let mut tags = images.iter().filter(|img| img.digest == digest).peekable();
    if tags.peek().is_none() {
        return Some("not present on this node".to_string());
    }
    if containers.iter().any(|id| id == digest) {
        return Some("used by a running container".to_string());
    }
    for img in tags {
        let image_ref = format!("{}:{}", img.repository, img.tag);
        if sandboxes.contains(&image_ref) {
            return Some("used by the pod sandboxes".to_string());
        }
        let requested = deletions.iter().any(|d| {
            d.digest == digest && d.repository == img.repository && d.tag == img.tag
        });
        if !requested {
            return Some(format!("{image_ref} is the same image and must stay"));
        }
    }
    None
}

fn remove_image(digest: &str) -> Result<(), std::io::Error> {
    let output = Command::new("/usr/local/bin/crictl-rmi")
        .arg(digest)
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    info!("Removed image {}", digest);
    Ok(())
}

fn parse_container_images(output: &str) -> Result<Vec<String>, std::io::Error> {
    let parsed: CrictlContainers = serde_json::from_str(output)?;
    Ok(parsed
        .containers
        .into_iter()
        .flat_map(|c| [c.image_ref, c.image.image])
        .collect())
}

/// crictl prints one object for a single sandbox, and an array for several.
fn parse_sandbox_images(output: &str) -> Result<Vec<String>, std::io::Error> {
    let sandboxes = match serde_json::from_str(output)? {
        serde_json::Value::Array(sandboxes) => sandboxes,
        sandbox => vec![sandbox],
    };
    sandboxes
        .iter()
        .map(|sandbox| {
            sandbox["info"]["image"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| std::io::Error::other("pod sandbox without an image"))
        })
        .collect()
}

pub fn execute_pull_image_command(repository: &str, tag: &str) -> Result<(), std::io::Error> {
    let image_ref = format!("{repository}:{tag}");
    let images = parse_images(&execute_list_image_command()?);
    if images
        .iter()
        .any(|img| img.repository == repository && img.tag == tag)
    {
        info!("Image {} already present on this node, skipping pull", image_ref);
        return Ok(());
    }

    let mut child = Command::new("/usr/local/bin/crictl-pull")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(image_ref.as_bytes())?;
        stdin.write_all(b"\n")?;
    }

    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    if output.status.success() {
        info!("Successfully pulled image {}", image_ref);
        Ok(())
    } else {
        error!(
            "Failed to pull image {} status={}: {} {}",
            image_ref,
            output.status,
            stdout.trim(),
            stderr.trim()
        );
        Err(std::io::Error::other(format!(
            "Failed to pull image {image_ref}"
        )))
    }
}

fn split_repo_tag(repo_tag: &str) -> (String, String) {
    let name_start = repo_tag.rfind('/').map(|i| i + 1).unwrap_or(0);
    match repo_tag[name_start..].rfind(':') {
        Some(relative_colon) => {
            let split_at = name_start + relative_colon;
            (
                repo_tag[..split_at].to_string(),
                repo_tag[split_at + 1..].to_string(),
            )
        }
        None => (repo_tag.to_string(), "latest".to_string()),
    }
}

fn json_size_to_bytes(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::Number(n) => n.as_u64().unwrap_or(0),
        serde_json::Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes == 0 {
        return "0B".to_string();
    }

    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{}{}", bytes, UNITS[unit])
    } else {
        format!("{:.1}{}", size, UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_images_expands_repo_tags_and_formats_size() {
        let json = r#"{"images":[{"id":"sha256:abc","repoTags":["docker.io/library/nginx:1.27","registry.example:5000/app:v2"],"size":1048576}]}"#;
        let images = parse_images(json);

        assert_eq!(images.len(), 2);
        assert_eq!(images[0].repository, "docker.io/library/nginx");
        assert_eq!(images[0].tag, "1.27");
        assert_eq!(images[0].digest, "sha256:abc");
        assert_eq!(images[0].size, "1.0MB");
        assert_eq!(images[1].repository, "registry.example:5000/app");
        assert_eq!(images[1].tag, "v2");
    }

    #[test]
    fn parse_images_defaults_tag_to_latest_without_colon() {
        let json = r#"{"images":[{"id":"sha256:id","repoTags":["docker.io/busybox"],"size":100}]}"#;
        let images = parse_images(json);

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].repository, "docker.io/busybox");
        assert_eq!(images[0].tag, "latest");
        assert_eq!(images[0].size, "100B");
    }

    #[test]
    fn parse_images_uses_none_placeholder_when_repo_tags_empty() {
        let json = r#"{"images":[{"id":"sha256:id","repoTags":[],"size":0}]}"#;
        let images = parse_images(json);

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].repository, "<none>");
        assert_eq!(images[0].tag, "<none>");
        assert_eq!(images[0].size, "0B");
    }

    #[test]
    fn parse_images_accepts_string_sizes() {
        let json = r#"{"images":[{"id":"sha256:a","repoTags":["x:1"],"size":"2048"}]}"#;
        let images = parse_images(json);

        assert_eq!(images[0].size, "2.0KB");
    }

    #[test]
    fn list_images_fails_when_the_command_fails() {
        assert!(run_command("false").is_err());
        assert!(run_command("/does/not/exist").is_err());
    }

    #[test]
    fn parse_images_returns_empty_on_invalid_json() {
        assert!(parse_images("not-json").is_empty());
    }

    fn image(repository: &str, tag: &str, digest: &str) -> ImageInfo {
        ImageInfo {
            repository: repository.into(),
            tag: tag.into(),
            digest: digest.into(),
            size: "1MB".into(),
            date: "".into(),
        }
    }

    fn deletion(repository: &str, tag: &str, digest: &str) -> ImageDeletion {
        ImageDeletion {
            repository: repository.into(),
            tag: tag.into(),
            digest: digest.into(),
        }
    }

    #[test]
    fn removal_is_blocked_only_when_the_image_must_stay() {
        let images = [
            image("app", "v1", "sha256:app"),
            image("app", "latest", "sha256:app"),
            image("docker.io/pause", "3.6", "sha256:pause"),
        ];
        let v1 = deletion("app", "v1", "sha256:app");
        let latest = deletion("app", "latest", "sha256:app");
        let pause = deletion("docker.io/pause", "3.6", "sha256:pause");
        let blocker = |digest: &str, deletions: &[ImageDeletion], containers: &[&str]| {
            let containers: Vec<String> = containers.iter().map(|c| c.to_string()).collect();
            let sandboxes = ["docker.io/pause:3.6".to_string()];
            removal_blocker(digest, &images, deletions, &containers, &sandboxes)
        };

        let both = [v1, latest];
        assert_eq!(blocker("sha256:app", &both, &["sha256:other"]), None);
        assert!(blocker("sha256:app", &both, &["sha256:app"]).is_some());
        assert!(blocker("sha256:app", &both[..1], &[]).is_some());
        assert!(blocker("sha256:pause", &[pause], &[]).is_some());
        assert!(blocker("sha256:gone", &[], &[]).is_some());
    }

    #[test]
    fn parse_container_images_reads_ids_and_rejects_unknown_formats() {
        let json = r#"{"containers":[{"imageRef":"sha256:a","image":{"image":"sha256:b"}}]}"#;
        assert_eq!(parse_container_images(json).unwrap(), ["sha256:a", "sha256:b"]);
        assert!(parse_container_images("{}").is_err());
        assert!(parse_container_images("").is_err());
    }

    #[test]
    fn parse_sandbox_images_accepts_one_or_several_sandboxes() {
        let one = r#"{"info":{"image":"pause:3.6"}}"#;
        assert_eq!(parse_sandbox_images(one).unwrap(), ["pause:3.6"]);
        assert_eq!(parse_sandbox_images(&format!("[{one},{one}]")).unwrap().len(), 2);
        assert!(parse_sandbox_images(r#"{"info":{}}"#).is_err());
    }
}
