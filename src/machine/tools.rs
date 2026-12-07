//! Model-facing schemas and adapters for the four built-in tools.
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use super::approvals::{self, Gate};
use super::{computer, provider};
use super::{link_app, Runtime};
use crate::{config::Config, session::Origin};

/// The tools: the four file and command tools, on macOS the computer-use
/// tools, then those the embedding host registered (provider.rs).
pub fn names() -> Vec<String> {
    let mut n: Vec<String> = ["read", "write", "edit", "exec"].into_iter().map(String::from).collect();
    if crate::computer::supported() {
        n.extend(crate::computer::TOOLS.iter().map(|s| s.to_string()));
    }
    n.extend(provider::names());
    n
}

/// `tools.list {approvals?}`: the tools this caller may call, each
/// description saying when it waits for the person (see approvals.rs).
pub fn list(cfg: &Config, origin: &Origin, params: &Value) -> Value {
    let opted_in = params.get("approvals").and_then(Value::as_bool).unwrap_or(false);
    let tools = [
        ("read", "fs.read", "Read a local UTF-8 file. Paths are absolute or start with ~/. Results are limited to 64 KiB and include next_offset for continuation.", json!({
            "path": {"type":"string"}, "offset":{"type":"integer","minimum":1,"default":1},
            "limit":{"type":"integer","minimum":1,"maximum":10000,"default":2000}
        }), vec!["path"]),
        ("write", "fs.write", "Create or overwrite a local file with UTF-8 text. Parent directories are created. Paths are absolute or start with ~/.", json!({
            "path":{"type":"string"},"content":{"type":"string"}
        }), vec!["path", "content"]),
        ("edit", "fs.edit", "Replace exactly one occurrence of old_text with new_text in a local UTF-8 file. No write occurs if the match is missing or ambiguous. Include enough context for a unique match.", json!({
            "path":{"type":"string"},"old_text":{"type":"string","minLength":1},"new_text":{"type":"string"}
        }), vec!["path", "old_text", "new_text"]),
        ("exec", "exec", "Run a local command, or read/cancel a previous execution. Start with argv (no shell) or command (/bin/sh -c). Use a stable execution_id when retrying start to avoid duplicates. Read incrementally with returned byte cursors until status=completed and has_more=false. No coding agent is required; commands use installed programs.", json!({
            "action":{"type":"string","enum":["start","read","cancel"],"default":"start"},
            "argv":{"type":"array","items":{"type":"string"},"minItems":1},
            "command":{"type":"string"},"cwd":{"type":"string"},
            "timeout_ms":{"type":"integer","minimum":1,"maximum":1800000},
            "env":{"type":"object","additionalProperties":{"type":"string"}},"stdin":{"type":"string"},
            "app_name":{"type":"string"},"execution_id":{"type":"string","minLength":1,"maxLength":128},
            "stdout_offset":{"type":"integer","minimum":0},"stderr_offset":{"type":"integer","minimum":0},
            "limit":{"type":"integer","minimum":4,"maximum":65536},
            "wait_ms":{"type":"integer","minimum":0,"maximum":30000,"default":1000}
        }), vec![]),
    ];
    let mut list: Vec<Value> = tools
        .into_iter()
        .filter_map(|(name, _, description, properties, required)| {
            let note = approvals::offered(cfg, origin, name, opted_in)?;
            Some(json!({"name":name,"description":format!("{description}{note}"),"input_schema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}))
        })
        .collect();
    list.extend(computer::list(cfg, origin, opted_in));
    list.extend(provider::list(cfg, origin, opted_in));
    Value::Array(list)
}

/// `tools.call {name, arguments, approvals?, session?}`. `session` scopes
/// an `allow_session` answer (the hub's conversation, any opaque string).
pub async fn call(runtime: &Runtime, cfg: &Config, origin: &Origin, params: Value) -> Result<Value> {
    #[derive(Deserialize)]
    struct Call {
        name: String,
        arguments: Value,
        #[serde(default)]
        approvals: bool,
        #[serde(default)]
        session: String,
        /// Return images as base64 `images` (computer and host tools).
        #[serde(default)]
        images: bool,
        /// Computer tools: the product the helper runs under when the link
        /// names none (0.3.17).
        #[serde(default)]
        app_name: Option<String>,
        /// Computer tools: the hub's turn (any opaque string). The person's
        /// Stop on the screen holds for that turn; a call of another turn
        /// lifts it (0.3.18).
        #[serde(default)]
        turn: Option<String>,
        /// Computer and host tools: PUT images here instead of returning
        /// their bytes (0.3.17).
        #[serde(default)]
        image_upload: Option<ImageUpload>,
        /// `write` tool: stream a file from this signed URL straight to `path`
        /// instead of passing inline UTF-8 `content` (symmetric to `image_upload`).
        #[serde(default)]
        file_download: Option<super::download::FileDownload>,
    }
    #[derive(Deserialize)]
    struct ImageUpload {
        url: String,
    }
    let mut p: Call = serde_json::from_value(params).context("tools.call params")?;
    if p.file_download.is_some() && p.name != "write" {
        bail!("file_download is only supported for the write tool");
    }
    if computer::is_tool(&p.name) {
        if !p.arguments.is_object() {
            bail!("arguments must be an object");
        }
        let opts = computer::CallOpts {
            approvals: p.approvals,
            session: p.session,
            images: p.images,
            app_name: p.app_name,
            image_upload: p.image_upload.map(|u| u.url),
            turn: p.turn,
        };
        return computer::call(runtime, cfg, origin, &p.name, p.arguments, opts).await;
    }
    if provider::is_tool(&p.name) {
        if !p.arguments.is_object() {
            bail!("arguments must be an object");
        }
        let opts = provider::CallOpts {
            approvals: p.approvals,
            session: p.session,
            images: p.images,
            image_upload: p.image_upload.map(|u| u.url),
        };
        return provider::call(runtime, cfg, origin, &p.name, p.arguments, opts).await;
    }
    if !names().contains(&p.name) {
        bail!("unknown built-in tool `{}`", p.name);
    }
    let Some(args_obj) = p.arguments.as_object_mut() else {
        bail!("arguments must be an object");
    };
    args_obj.remove("_agl");
    if let Some(dl) = p.file_download {
        if args_obj.contains_key("content") {
            bail!("provide either content or file_download, not both");
        }
        args_obj.insert("_agl".into(), json!({ "file_download": dl }));
    }
    match approvals::gate(cfg, origin, &p.name, &p.arguments, p.approvals) {
        Gate::Allow => run(runtime, cfg, origin, &p.name, p.arguments).await,
        Gate::Deny(e) => bail!(e),
        Gate::Ask(_) if runtime.approvals.granted(origin, &p.session, &p.name) => run(runtime, cfg, origin, &p.name, p.arguments).await,
        Gate::Ask(title) => Ok(runtime.approvals.hold(origin, &p.session, &p.name, &p.name, p.arguments, title)),
    }
}

/// `tools.approve {approval_id, decision}`: answers a held call. allow /
/// allow_session run it and return its result; deny fails it.
pub async fn approve(runtime: &Runtime, cfg: &Config, origin: &Origin, params: Value) -> Result<Value> {
    let id = params.get("approval_id").and_then(Value::as_str).context("approval_id is required")?;
    let decision = params.get("decision").and_then(Value::as_str).context("decision is required")?;
    let (name, args) = runtime.approvals.take(origin, id, decision)?;
    if computer::is_tool(&name) {
        return computer::approved(runtime, cfg, origin, &name, args).await;
    }
    if provider::is_tool(&name) {
        return provider::approved(runtime, cfg, origin, &name, args).await;
    }
    // The link may have been changed meanwhile; its ceiling still holds.
    if let Gate::Deny(e) = approvals::gate(cfg, origin, &name, &args, true) {
        bail!(e);
    }
    run(runtime, cfg, origin, &name, args).await
}

/// Runs one built-in tool; the caller has checked it may.
async fn run(runtime: &Runtime, cfg: &Config, origin: &Origin, name: &str, mut args: Value) -> Result<Value> {
    let object = args.as_object_mut().context("arguments must be an object")?;
    match name {
        "read" => {
            object.insert("encoding".into(), json!("utf8"));
            super::read(args).await
        }
        "write" => {
            let dl = object
                .remove("_agl")
                .and_then(|mut v| v.as_object_mut().and_then(|m| m.remove("file_download")))
                .map(serde_json::from_value::<super::download::FileDownload>)
                .transpose()
                .context("file_download params")?;
            if let Some(dl) = dl {
                super::write_download(origin, args, &dl).await
            } else {
                let _guard = runtime.files.lock().await;
                super::write(args).await
            }
        }
        "edit" => {
            let _guard = runtime.files.lock().await;
            super::edit(args).await
        }
        "exec" => {
            let action = object.remove("action").unwrap_or(json!("start"));
            match action.as_str() {
                Some("start") => {
                    let wait = object.remove("wait_ms").unwrap_or(json!(1000));
                    if wait.as_u64().is_none_or(|n| n > 30_000) {
                        bail!("wait_ms must be 0..30000");
                    }
                    // Cursors belong to read, not to a command's identity.
                    object.remove("stdout_offset");
                    object.remove("stderr_offset");
                    let limit = object.remove("limit");
                    if limit.as_ref().is_some_and(|v| v.as_u64().is_none_or(|n| !(4..=65536).contains(&n))) {
                        bail!("limit must be 4..65536");
                    }
                    let mut result = runtime.executions.start(args, link_app(cfg, origin), origin)?;
                    result["wait_ms"] = wait;
                    if let Some(limit) = limit {
                        result["limit"] = limit;
                    }
                    runtime.executions.read(result, origin).await
                }
                Some("read") => runtime.executions.read(args, origin).await,
                Some("cancel") => runtime.executions.cancel(args, origin),
                _ => bail!("exec action must be start, read or cancel"),
            }
        }
        _ => bail!("unknown built-in tool `{name}`"),
    }
}
