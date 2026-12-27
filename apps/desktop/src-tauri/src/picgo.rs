use crate::models::PicGoHealthStatus;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::net::TcpStream;
use url::Url;

#[derive(Debug, Serialize)]
struct PicGoUploadRequest<'a> {
    list: &'a [String],
}

#[derive(Debug, Deserialize)]
struct PicGoUploadResponse {
    success: bool,
    result: Option<Vec<String>>,
    message: Option<String>,
}

pub fn validate_loopback_picgo_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|e| format!("Invalid PicGo URL: {e}"))?;
    if parsed.scheme() != "http" {
        return Err("PicGo local server must use http://".to_string());
    }
    match parsed.host_str() {
        Some("127.0.0.1") | Some("localhost") => Ok(parsed),
        other => Err(format!(
            "PicGo server must be loopback (127.0.0.1/localhost), got: {other:?}"
        )),
    }
}

/// Checks whether the local PicGo HTTP server port is listening WITHOUT sending POST /upload
/// (an empty POST /upload causes PicGo to upload the user's clipboard!).
pub async fn check_picgo_health(endpoint: &str) -> PicGoHealthStatus {
    let parsed = match validate_loopback_picgo_url(endpoint) {
        Ok(u) => u,
        Err(e) => {
            return PicGoHealthStatus {
                reachable: false,
                endpoint: endpoint.to_string(),
                detail: e,
            };
        }
    };

    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port().unwrap_or(36677);
    let addr = format!("{host}:{port}");

    match tokio::time::timeout(Duration::from_millis(800), TcpStream::connect(&addr)).await {
        Ok(Ok(_stream)) => PicGoHealthStatus {
            reachable: true,
            endpoint: endpoint.to_string(),
            detail: format!("PicGo 本地服务已就绪 ({addr})，同步到 Obsidian 时可直接批量上传"),
        },
        Ok(Err(e)) => PicGoHealthStatus {
            reachable: false,
            endpoint: endpoint.to_string(),
            detail: format!("无法连接 PicGo ({addr})：{e}。请确认 PicGo 已启动并开启 Server。"),
        },
        Err(_) => PicGoHealthStatus {
            reachable: false,
            endpoint: endpoint.to_string(),
            detail: format!("连接 PicGo ({addr}) 超时。"),
        },
    }
}

/// Uploads local absolute file paths to PicGo HTTP Server (used during Obsidian B1 sync).
#[allow(dead_code)]
pub async fn upload_files_via_picgo(
    endpoint: &str,
    uploader: &str,
    config_name: &str,
    local_paths: &[String],
) -> Result<Vec<String>, String> {
    if local_paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut url = validate_loopback_picgo_url(endpoint)?;
    {
        let mut qp = url.query_pairs_mut();
        if !uploader.trim().is_empty() {
            qp.append_pair("uploader", uploader.trim());
        }
        if !config_name.trim().is_empty() {
            qp.append_pair("configName", config_name.trim());
        }
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .post(url)
        .json(&PicGoUploadRequest { list: local_paths })
        .send()
        .await
        .map_err(|e| format!("PicGo request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("PicGo HTTP error: {}", resp.status()));
    }

    let body: PicGoUploadResponse = resp
        .json()
        .await
        .map_err(|e| format!("Invalid PicGo JSON response: {e}"))?;

    if !body.success {
        return Err(body
            .message
            .unwrap_or_else(|| "PicGo reported upload failure".to_string()));
    }

    let urls = body.result.unwrap_or_default();
    if urls.len() != local_paths.len() {
        return Err(format!(
            "PicGo returned {} URLs for {} files",
            urls.len(),
            local_paths.len()
        ));
    }

    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_loopback_only_picgo_endpoint() {
        assert!(validate_loopback_picgo_url("http://127.0.0.1:36677/upload").is_ok());
        assert!(validate_loopback_picgo_url("http://localhost:36677/upload").is_ok());
        assert!(validate_loopback_picgo_url("https://evil.example.com/upload").is_err());
        assert!(validate_loopback_picgo_url("http://10.0.0.5:36677/upload").is_err());
    }
}
