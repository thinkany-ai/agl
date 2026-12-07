//! Out-of-band file downloads for the `write` built-in tool: streams bytes
//! from a caller-provided signed URL straight to disk, mirroring `images.rs`
//! (`image_upload`) so large binary files never cross the HTTP poll link.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, ETAG};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

/// Default size cap for one `file_download` (100 MiB, matching `MAX_FILE_BYTES`).
pub const DEFAULT_MAX_BYTES: u64 = super::MAX_FILE_BYTES;
/// Hard ceiling for one `file_download` (400 MiB, matching `session_file`).
pub const HARD_MAX_BYTES: u64 = 400 * 1024 * 1024;
/// Default timeout for one `file_download`.
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// Hard timeout ceiling for one `file_download` (5 minutes).
pub const MAX_TIMEOUT_MS: u64 = 300_000;

/// Top-level `file_download` option on `tools.call` for the `write` tool.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FileDownload {
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Defaults to true (same as inline `write`). When false, fails without
    /// downloading if the target path already exists.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

/// Removes a temporary `.part` file if the download fails or is cancelled.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Validates a download URL: HTTPS, or HTTP to loopback (for local dev hubs).
/// No credentials or fragment in the URL; errors never include the URL.
pub(crate) fn download_url(raw: &str) -> Result<reqwest::Url> {
    super::images::upload_url(raw).map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("invalid") {
            anyhow!("invalid download URL")
        } else {
            anyhow!("expected an HTTPS download URL")
        }
    })
}

fn build_headers(raw: &HashMap<String, String>) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (k, v) in raw {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|_| anyhow!("invalid download header name"))?;
        let val = HeaderValue::from_str(v).map_err(|_| anyhow!("invalid download header value"))?;
        map.insert(name, val);
    }
    Ok(map)
}

/// Downloads `spec.url` and atomically writes it to `dest`.
/// Errors never contain the URL or header values (they may carry signed tokens).
pub(crate) async fn download_to_path(dest: &Path, spec: &FileDownload) -> Result<Value> {
    let url = download_url(&spec.url)?;
    let headers = build_headers(&spec.headers)?;

    let max_bytes = spec.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    if max_bytes == 0 || max_bytes > HARD_MAX_BYTES {
        bail!("max_bytes must be 1..={HARD_MAX_BYTES}");
    }
    let timeout_ms = spec.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
        bail!("timeout_ms must be 1..={MAX_TIMEOUT_MS}");
    }
    let overwrite = spec.overwrite.unwrap_or(true);

    // Pre-flight checks before hitting the network.
    let existing_meta = match tokio::fs::metadata(dest).await {
        Ok(m) => {
            if m.is_dir() {
                bail!("path is a directory: {}", dest.display());
            }
            Some(m)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("stat {}", dest.display())),
    };
    let existed = existing_meta.is_some() || tokio::fs::symlink_metadata(dest).await.is_ok();
    if existed && !overwrite {
        bail!("file already exists: {}", dest.display());
    }

    let parent = dest.parent().context("path has no parent directory")?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("create {}", parent.display()))?;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_millis(timeout_ms))
        .build()
        .map_err(|_| anyhow!("no HTTP client"))?;

    let mut response = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                anyhow!("download timed out")
            } else if e.is_connect() {
                anyhow!("download could not connect")
            } else {
                anyhow!("download request failed")
            }
        })?;

    if response.status() != reqwest::StatusCode::OK {
        bail!("download failed (HTTP {})", response.status().as_u16());
    }

    if let Some(len) = response.content_length() {
        if len > max_bytes {
            bail!("file exceeds max_bytes limit ({max_bytes} bytes)");
        }
    }

    let etag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let tmp = parent.join(format!(
        ".{}.agl-{}",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        uuid::Uuid::new_v4().simple()
    ));
    let mut guard = TempFileGuard::new(tmp.clone());

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&tmp)
        .await
        .with_context(|| format!("write {}", dest.display()))?;

    let mut written: u64 = 0;
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        if e.is_timeout() {
            anyhow!("download timed out")
        } else {
            anyhow!("download stream failed")
        }
    })? {
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            bail!("file exceeds max_bytes limit ({max_bytes} bytes)");
        }
        file.write_all(&chunk)
            .await
            .with_context(|| format!("write {}", dest.display()))?;
    }

    if let Some(meta) = &existing_meta {
        file.set_permissions(meta.permissions())
            .await
            .with_context(|| format!("write {}", dest.display()))?;
    }
    file.flush()
        .await
        .with_context(|| format!("write {}", dest.display()))?;
    file.sync_data()
        .await
        .with_context(|| format!("write {}", dest.display()))?;
    drop(file);

    if overwrite {
        tokio::fs::rename(&tmp, dest)
            .await
            .with_context(|| format!("write {}", dest.display()))?;
        guard.disarm();
    } else {
        // Atomic non-overwriting publish: fails with AlreadyExists if raced.
        match tokio::fs::hard_link(&tmp, dest).await {
            Ok(()) => {
                // Temp file still needs removal; keep guard armed so Drop removes it.
                let _ = tokio::fs::remove_file(&tmp).await;
                guard.disarm();
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!("file already exists: {}", dest.display());
            }
            Err(e) => return Err(e).with_context(|| format!("write {}", dest.display())),
        }
    }

    let mut out = json!({
        "path": dest.display().to_string(),
        "size": written,
        "overwritten": existed,
    });
    if let Some(etag) = etag {
        out["etag"] = json!(etag);
    }
    if let Some(ct) = content_type {
        out["content_type"] = json!(ct);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{HeaderMap as AxumHeaders, StatusCode},
        response::IntoResponse,
        routing::get,
        Router,
    };
    use tokio::net::TcpListener;

    async fn start_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn validates_download_urls_without_leaking_secrets() {
        assert!(download_url("https://bucket.example/obj?X-Amz-Signature=secret").is_ok());
        assert!(download_url("http://127.0.0.1:9000/obj").is_ok());
        assert!(download_url("http://localhost:9000/obj").is_ok());
        let err = download_url("http://bucket.example/obj?token=supersecret").unwrap_err();
        assert!(!format!("{err:#}").contains("supersecret"));
        assert!(download_url("file:///etc/passwd").is_err());
        assert!(download_url("https://user:pass@bucket.example/obj").is_err());
        assert!(download_url("https://bucket.example/obj#frag").is_err());
    }

    #[tokio::test]
    async fn streams_binary_file_and_checks_headers() {
        let payload = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff, 0x42];
        let body = payload.clone();
        let app = Router::new().route(
            "/img.png",
            get(move |headers: AxumHeaders| {
                let body = body.clone();
                async move {
                    if headers.get("if-match").and_then(|v| v.to_str().ok()) != Some("\"abc\"") {
                        return StatusCode::PRECONDITION_FAILED.into_response();
                    }
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "image/png"), (ETAG, "\"abc\"")],
                        body,
                    )
                        .into_response()
                }
            }),
        );
        let (base, server) = start_server(app).await;
        let dir = std::env::temp_dir().join(format!("agl-dl-{}", uuid::Uuid::new_v4().simple()));
        let dest = dir.join("nested/poster.png");

        // Wrong ETag -> HTTP 412, no file written.
        let mut bad_headers = HashMap::new();
        bad_headers.insert("If-Match".into(), "\"wrong\"".into());
        let err = download_to_path(
            &dest,
            &FileDownload {
                url: format!("{base}/img.png?sig=secret123"),
                headers: bad_headers,
                max_bytes: None,
                timeout_ms: None,
                overwrite: None,
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("HTTP 412"));
        assert!(!format!("{err:#}").contains("secret123"));
        assert!(!dest.exists());

        // Matching ETag -> written atomically with metadata.
        let mut headers = HashMap::new();
        headers.insert("If-Match".into(), "\"abc\"".into());
        let res = download_to_path(
            &dest,
            &FileDownload {
                url: format!("{base}/img.png"),
                headers: headers.clone(),
                max_bytes: None,
                timeout_ms: None,
                overwrite: Some(false),
            },
        )
        .await
        .unwrap();
        assert_eq!(res["size"], payload.len());
        assert_eq!(res["overwritten"], false);
        assert_eq!(res["etag"], "\"abc\"");
        assert_eq!(res["content_type"], "image/png");
        assert_eq!(std::fs::read(&dest).unwrap(), payload);

        // overwrite: false fails if target already exists.
        let err = download_to_path(
            &dest,
            &FileDownload {
                url: format!("{base}/img.png"),
                headers: headers.clone(),
                max_bytes: None,
                timeout_ms: None,
                overwrite: Some(false),
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("already exists"));

        // overwrite: true succeeds and reports overwritten: true.
        let res = download_to_path(
            &dest,
            &FileDownload {
                url: format!("{base}/img.png"),
                headers,
                max_bytes: None,
                timeout_ms: None,
                overwrite: Some(true),
            },
        )
        .await
        .unwrap();
        assert_eq!(res["overwritten"], true);

        server.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn enforces_max_bytes_and_refuses_redirects() {
        let app = Router::new()
            .route("/big", get(|| async { vec![0xab; 1024] }))
            .route(
                "/redirect",
                get(|| async { (StatusCode::FOUND, [("location", "https://example.com/x")]) }),
            );
        let (base, server) = start_server(app).await;
        let dir = std::env::temp_dir().join(format!("agl-dl-lim-{}", uuid::Uuid::new_v4().simple()));
        let dest = dir.join("out.bin");

        let err = download_to_path(
            &dest,
            &FileDownload {
                url: format!("{base}/big"),
                headers: HashMap::new(),
                max_bytes: Some(512),
                timeout_ms: None,
                overwrite: None,
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("max_bytes"));
        assert!(!dest.exists());

        let err = download_to_path(
            &dest,
            &FileDownload {
                url: format!("{base}/redirect"),
                headers: HashMap::new(),
                max_bytes: None,
                timeout_ms: None,
                overwrite: None,
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("HTTP 302"));
        assert!(!dest.exists());

        // No leftover temp files in dir.
        if dir.exists() {
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        }

        server.abort();
        let _ = std::fs::remove_dir_all(dir);
    }
}
