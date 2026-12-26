use crate::commands;
use log::{error, info};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::error::Error;

#[derive(Debug, Serialize, Deserialize)]
pub struct ImageInfo {
    pub repository: String,
    pub tag: String,
    pub digest: String,
    pub size: String,
    pub date: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImageCommand {
    pub repository: String,
    pub tag: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImageDeletion {
    pub repository: String,
    pub tag: String,
    pub digest: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServerResponse {
    pub ok: bool,
    #[serde(default)]
    pub deletions: Vec<ImageDeletion>,
    #[serde(default)]
    pub pulls: Vec<ImageCommand>,
}

pub async fn send_to_server(
    images: Vec<ImageInfo>,
    hostname: String,
    base_url: String,
) -> Result<(), Box<dyn Error>> {
    let server_url = format!("{base_url}/api/register");

    let client = Client::new();
    let response = match client
        .post(server_url)
        .header("hostname", hostname.as_str())
        .json(&images)
        .send()
        .await
    {
        Ok(response) => response,
        Err(e) => {
            error!("Failed to send data to server: {}", e);
            return Ok(());
        }
    };

    if response.status().is_success() {
        info!("Data sent successfully");

        let body = match response.json::<ServerResponse>().await {
            Ok(body) => body,
            Err(e) => {
                error!("Server response could not be parsed: {}", e);
                return Ok(());
            }
        };
        info!(
            "Received {} image deletion command(s) and {} pull command(s) from server",
            body.deletions.len(),
            body.pulls.len()
        );

        match commands::execute_remove_images_command(body.deletions) {
            Ok(settled) if !settled.is_empty() => {
                send_ack(&client, &hostname, &base_url, "/api/images/deletion/ack", &settled).await;
            }
            Ok(_) => {}
            Err(e) => error!("Error while trying to remove images: {}", e),
        }

        let mut acked_pulls: Vec<ImageCommand> = Vec::new();
        for pull in body.pulls {
            info!(
                "Pull requested for image {}:{}",
                pull.repository, pull.tag
            );
            match commands::execute_pull_image_command(&pull.repository, &pull.tag) {
                Ok(()) => acked_pulls.push(pull),
                Err(e) => {
                    error!(
                        "Error while trying to pull image {}:{} - {}",
                        pull.repository, pull.tag, e
                    );
                }
            }
        }

        if !acked_pulls.is_empty() {
            send_ack(&client, &hostname, &base_url, "/api/images/pull/ack", &acked_pulls).await;
        }
    } else {
        error!("Failed to send data: {}", response.status());
    }

    Ok(())
}

async fn send_ack<T: Serialize>(
    client: &Client,
    hostname: &str,
    base_url: &str,
    path: &str,
    commands: &[T],
) {
    let server_url = format!("{base_url}{path}");
    match client
        .post(server_url)
        .header("hostname", hostname)
        .json(commands)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            info!(
                "Acknowledged {} command(s) on {}",
                commands.len(),
                path
            );
        }
        Ok(response) => {
            error!("Failed to acknowledge on {}: {}", path, response.status());
        }
        Err(e) => {
            error!("Failed to acknowledge on {}: {}", path, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn server_response_deserializes_with_default_command_lists() {
        let body: ServerResponse = serde_json::from_str(r#"{"ok":true}"#).unwrap();

        assert!(body.ok);
        assert!(body.deletions.is_empty());
        assert!(body.pulls.is_empty());
    }

    #[tokio::test]
    async fn register_posts_inventory_with_hostname_header() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/api/register"))
            .and(header("hostname", "node-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let images = vec![ImageInfo {
            repository: "docker.io/nginx".into(),
            tag: "alpine".into(),
            digest: "sha256:abc".into(),
            size: "10MB".into(),
            date: "2024-01-01T00:00:00Z".into(),
        }];

        send_to_server(images, "node-test".into(), mock_server.uri())
            .await
            .unwrap();
    }
}
