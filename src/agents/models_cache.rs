//! Persistent local cache and in-flight deduplication for `agents.models`.
//!
//! Model listing for CLIs such as `cursor-agent` or ACP agents spawns a full
//! process and queries remote APIs. Keeping the last good model catalog on
//! disk (`$AGL_HOME/models-cache.json`) keyed by `agent_id` — with binary
//! fingerprint and TTL as refresh signals rather than hard invalidation keys —
//! lets routine reconnects answer locally in <1ms and keeps working when a
//! background refresh hits transient network or timeout errors.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use super::AgentDef;
use crate::config;
use crate::protocol::now_ms;

/// How long a cached model list is served directly on non-forced refreshes.
pub const CACHE_TTL_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProbeFingerprint {
    pub bin_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin_mtime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CachedModels {
    pub bin_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin_mtime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,
    pub fetched_at: u64,
    pub models: Vec<Value>,
}

impl CachedModels {
    fn matches(&self, fp: &ProbeFingerprint) -> bool {
        self.bin_path == fp.bin_path
            && self.bin_mtime_ms == fp.bin_mtime_ms
            && self.bin_size == fp.bin_size
            && self.config_hash == fp.config_hash
    }
}

/// Fast filesystem + config fingerprint of an agent binary (spawns no process).
///
/// Resolving symlinks picks up versioned installs such as Cursor's
/// `~/.local/share/cursor-agent/versions/<ver>/cursor-agent`; mtime + size
/// catch in-place upgrades; `config_hash` hashes protocol, args and env so
/// custom-agent changes trigger a refresh without storing secrets on disk.
pub fn fingerprint_of(bin: &Path, def: &AgentDef) -> ProbeFingerprint {
    let resolved = std::fs::canonicalize(bin).unwrap_or_else(|_| bin.to_path_buf());
    let meta = std::fs::metadata(&resolved).ok();
    let bin_mtime_ms = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    let bin_size = meta.as_ref().map(|m| m.len());

    let mut hasher = Sha256::new();
    hasher.update(def.protocol.name().as_bytes());
    hasher.update([0]);
    for a in &def.args {
        hasher.update(a.as_bytes());
        hasher.update([0]);
    }
    hasher.update([1]);
    let mut env: Vec<(&str, &str)> = def.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    env.sort_unstable();
    for (k, v) in env {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update([0]);
    }
    let digest = format!("{:x}", hasher.finalize());

    ProbeFingerprint {
        bin_path: resolved.display().to_string(),
        bin_mtime_ms,
        bin_size,
        config_hash: Some(digest[..16].to_string()),
    }
}

/// Errors that indicate missing/invalid credentials rather than a transient
/// network or timeout failure: stale cache must not mask these.
pub fn is_auth_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "authentication failed",
        "not logged in",
        "login required",
        "please run /login",
        "cursor-agent login",
        "invalid api key",
        "api key is invalid",
        "credentials or api key are invalid",
        "unauthorized",
        "http 401",
        "status 401",
        "401 unauthorized",
        "token expired",
        "session expired",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Remove a cached entry (for example when the agent binary is uninstalled).
pub fn remove(agent_id: &str) {
    remove_at(&config::models_cache_path(), agent_id);
}

fn remove_at(path: &Path, agent_id: &str) {
    let _guard = file_lock().lock().unwrap();
    let mut map = read_map(path);
    if map.remove(agent_id).is_some() {
        let _ = write_map(path, &map);
    }
}

fn file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn read_map(path: &Path) -> HashMap<String, CachedModels> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, CachedModels>>(&s).ok())
        .unwrap_or_default()
}

fn write_map(path: &Path, map: &HashMap<String, CachedModels>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(map)?;
    config::write_private(path, &bytes)
}

#[derive(Clone)]
struct ProbeOutcome {
    models: Vec<Value>,
    fetched_at: u64,
}

type FlightResult = std::result::Result<ProbeOutcome, String>;

fn inflight_map() -> &'static Mutex<HashMap<(PathBuf, String), broadcast::Sender<FlightResult>>> {
    static MAP: OnceLock<Mutex<HashMap<(PathBuf, String), broadcast::Sender<FlightResult>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct FlightGuard {
    key: (PathBuf, String),
    tx: broadcast::Sender<FlightResult>,
    finished: bool,
}

impl FlightGuard {
    fn finish(mut self, res: FlightResult) {
        self.finished = true;
        inflight_map().lock().unwrap().remove(&self.key);
        let _ = self.tx.send(res);
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if !self.finished {
            inflight_map().lock().unwrap().remove(&self.key);
            let _ = self.tx.send(Err("model probe cancelled".into()));
        }
    }
}

/// Resolve models for `agent_id` using the default `$AGL_HOME/models-cache.json`.
pub async fn resolve<F, Fut>(agent_id: &str, fp: ProbeFingerprint, force: bool, probe: F) -> Result<Value>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<Value>>>,
{
    resolve_at(&config::models_cache_path(), agent_id, fp, force, now_ms(), CACHE_TTL_MS, probe).await
}

/// Core resolution flow (parameterised for deterministic unit testing).
pub(crate) async fn resolve_at<F, Fut>(
    cache_path: &Path,
    agent_id: &str,
    fp: ProbeFingerprint,
    force: bool,
    now: u64,
    ttl_ms: u64,
    probe: F,
) -> Result<Value>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<Value>>>,
{
    let cached = {
        let _g = file_lock().lock().unwrap();
        read_map(cache_path).remove(agent_id)
    };

    if !force {
        if let Some(entry) = &cached {
            if !entry.models.is_empty() && entry.matches(&fp) && now.saturating_sub(entry.fetched_at) < ttl_ms {
                return Ok(json!({
                    "agent": agent_id,
                    "models": entry.models,
                    "cached": true,
                    "fetched_at": entry.fetched_at,
                }));
            }
        }
    }

    // Deduplicate concurrent probes for the same (cache_path, agent_id).
    let key = (cache_path.to_path_buf(), agent_id.to_string());
    let waiter = {
        let mut map = inflight_map().lock().unwrap();
        if let Some(tx) = map.get(&key) {
            Some(tx.subscribe())
        } else {
            let (tx, _) = broadcast::channel(1);
            map.insert(key.clone(), tx.clone());
            None
        }
    };

    let outcome: FlightResult = match waiter {
        Some(mut rx) => match rx.recv().await {
            Ok(res) => res,
            Err(_) => Err("model probe ended without result".into()),
        },
        None => {
            let tx = {
                let map = inflight_map().lock().unwrap();
                map.get(&key).cloned().expect("inflight tx present")
            };
            let guard = FlightGuard { key, tx, finished: false };
            let res: FlightResult = match probe().await {
                Ok(models) => {
                    let fetched_at = now;
                    if !models.is_empty() {
                        let _g = file_lock().lock().unwrap();
                        let mut map = read_map(cache_path);
                        map.insert(
                            agent_id.to_string(),
                            CachedModels {
                                bin_path: fp.bin_path.clone(),
                                bin_mtime_ms: fp.bin_mtime_ms,
                                bin_size: fp.bin_size,
                                config_hash: fp.config_hash.clone(),
                                fetched_at,
                                models: models.clone(),
                            },
                        );
                        let _ = write_map(cache_path, &map);
                    }
                    Ok(ProbeOutcome { models, fetched_at })
                }
                Err(e) => Err(format!("{e:#}")),
            };
            guard.finish(res.clone());
            res
        }
    };

    match outcome {
        Ok(ProbeOutcome { models, fetched_at }) => {
            if models.is_empty() {
                if !force {
                    if let Some(entry) = cached.filter(|e| !e.models.is_empty()) {
                        return Ok(json!({
                            "agent": agent_id,
                            "models": entry.models,
                            "cached": true,
                            "stale": true,
                            "fetched_at": entry.fetched_at,
                            "warning": "model probe returned an empty list; using cached models",
                        }));
                    }
                }
                return Ok(json!({
                    "agent": agent_id,
                    "models": [],
                    "cached": false,
                    "fetched_at": fetched_at,
                }));
            }
            Ok(json!({
                "agent": agent_id,
                "models": models,
                "cached": false,
                "fetched_at": fetched_at,
            }))
        }
        Err(err) => {
            if is_auth_error(&err) {
                return Err(anyhow!("{err}"));
            }
            if !force {
                if let Some(entry) = cached.filter(|e| !e.models.is_empty()) {
                    return Ok(json!({
                        "agent": agent_id,
                        "models": entry.models,
                        "cached": true,
                        "stale": true,
                        "fetched_at": entry.fetched_at,
                        "warning": err,
                    }));
                }
            }
            Err(anyhow!("{err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn fp(path: &str, mtime: u64) -> ProbeFingerprint {
        ProbeFingerprint {
            bin_path: path.into(),
            bin_mtime_ms: Some(mtime),
            bin_size: Some(1234),
            config_hash: Some("abcdef0123456789".into()),
        }
    }

    fn temp_cache(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agl-models-cache-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("models-cache.json")
    }

    #[tokio::test]
    async fn hits_fresh_cache_and_refreshes_on_ttl_or_cli_change() {
        let path = temp_cache("fresh");
        let calls = Arc::new(AtomicUsize::new(0));
        let now = 1_000_000u64;

        // 1. Cold miss -> probes live and persists.
        let c = calls.clone();
        let r1 = resolve_at(&path, "cursor", fp("/bin/cursor-v1", 10), false, now, 60_000, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(vec![json!({"id": "gpt-5.6-sol-high", "name": "GPT-5.6 Sol"})])
        })
        .await
        .unwrap();
        assert_eq!(r1["cached"], false);
        assert_eq!(r1["models"].as_array().unwrap().len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 2. Within TTL and same fingerprint -> hits cache without probing.
        let c = calls.clone();
        let r2 = resolve_at(&path, "cursor", fp("/bin/cursor-v1", 10), false, now + 30_000, 60_000, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        })
        .await
        .unwrap();
        assert_eq!(r2["cached"], true);
        assert!(r2.get("stale").is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 3. CLI upgraded (different resolved path) -> refreshes live.
        let c = calls.clone();
        let r3 = resolve_at(&path, "cursor", fp("/bin/cursor-v2", 20), false, now + 31_000, 60_000, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(vec![json!({"id": "gpt-6", "name": "GPT-6"})])
        })
        .await
        .unwrap();
        assert_eq!(r3["cached"], false);
        assert_eq!(r3["models"][0]["id"], "gpt-6");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 4. TTL expired -> refreshes live.
        let c = calls.clone();
        let r4 = resolve_at(&path, "cursor", fp("/bin/cursor-v2", 20), false, now + 200_000, 60_000, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(vec![json!({"id": "gpt-6.2", "name": "GPT-6.2"})])
        })
        .await
        .unwrap();
        assert_eq!(r4["cached"], false);
        assert_eq!(r4["models"][0]["id"], "gpt-6.2");
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // 5. Force refresh bypasses fresh cache.
        let c = calls.clone();
        let r5 = resolve_at(&path, "cursor", fp("/bin/cursor-v2", 20), true, now + 201_000, 60_000, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(vec![json!({"id": "gpt-6.3", "name": "GPT-6.3"})])
        })
        .await
        .unwrap();
        assert_eq!(r5["cached"], false);
        assert_eq!(r5["models"][0]["id"], "gpt-6.3");
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn falls_back_to_stale_cache_on_transient_failure_but_never_on_auth_error() {
        let path = temp_cache("fallback");
        let now = 1_000_000u64;

        resolve_at(&path, "cursor", fp("/bin/cursor-v1", 10), false, now, 60_000, || async {
            Ok(vec![json!({"id": "gpt-5.6-sol-high", "name": "GPT-5.6 Sol"})])
        })
        .await
        .unwrap();

        // Expired + transient timeout -> serves stale cache with warning.
        let r = resolve_at(&path, "cursor", fp("/bin/cursor-v1", 10), false, now + 120_000, 60_000, || async {
            Err(anyhow!("timed out after 30s"))
        })
        .await
        .unwrap();
        assert_eq!(r["cached"], true);
        assert_eq!(r["stale"], true);
        assert_eq!(r["models"][0]["id"], "gpt-5.6-sol-high");
        assert!(r["warning"].as_str().unwrap().contains("timed out"));

        // Forced refresh + transient timeout -> surfaces error (without wiping disk cache).
        let err = resolve_at(&path, "cursor", fp("/bin/cursor-v1", 10), true, now + 121_000, 60_000, || async {
            Err(anyhow!("timed out after 30s"))
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert_eq!(read_map(&path).get("cursor").unwrap().models.len(), 1);

        // Auth failure -> never masked by stale cache even on non-forced refresh.
        let auth_err = resolve_at(&path, "cursor", fp("/bin/cursor-v1", 10), false, now + 122_000, 60_000, || async {
            Err(anyhow!("Authentication failed: your Cursor credentials or API key are invalid or expired."))
        })
        .await
        .unwrap_err();
        assert!(auth_err.to_string().contains("Authentication failed"));
    }

    #[tokio::test]
    async fn deduplicates_concurrent_probes_for_same_agent() {
        let path = temp_cache("singleflight");
        let calls = Arc::new(AtomicUsize::new(0));
        let now = 1_000_000u64;

        let p1 = path.clone();
        let c1 = calls.clone();
        let t1 = tokio::spawn(async move {
            resolve_at(&p1, "cursor", fp("/bin/cursor-v1", 10), false, now, 60_000, || async move {
                c1.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                Ok(vec![json!({"id": "m1", "name": "M1"})])
            })
            .await
        });

        // Give t1 a moment to enter the in-flight map.
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        let p2 = path.clone();
        let c2 = calls.clone();
        let t2 = tokio::spawn(async move {
            resolve_at(&p2, "cursor", fp("/bin/cursor-v1", 10), false, now, 60_000, || async move {
                c2.fetch_add(1, Ordering::SeqCst);
                Ok(vec![json!({"id": "m2", "name": "M2"})])
            })
            .await
        });

        let (r1, r2) = tokio::join!(t1, t2);
        let r1 = r1.unwrap().unwrap();
        let r2 = r2.unwrap().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(r1["models"][0]["id"], "m1");
        assert_eq!(r2["models"][0]["id"], "m1");
    }

    #[test]
    fn remove_clears_cached_entry() {
        let path = temp_cache("remove");
        let mut map = HashMap::new();
        map.insert(
            "cursor".into(),
            CachedModels {
                bin_path: "/bin/cursor".into(),
                bin_mtime_ms: None,
                bin_size: None,
                config_hash: None,
                fetched_at: 1,
                models: vec![json!({"id": "a", "name": "A"})],
            },
        );
        write_map(&path, &map).unwrap();
        assert!(read_map(&path).contains_key("cursor"));
        remove_at(&path, "cursor");
        assert!(!read_map(&path).contains_key("cursor"));
    }
}
