//! Single source of truth for classifying local agent CLI/runtime errors into
//! closed, structured error codes (`error_code`).
//!
//! Both turn failures (`session.rs`) and model-list probe failures
//! (`models_cache.rs`) classify through this module so callers (hubs, desktop
//! apps, web clients) do not each maintain divergent stderr regexes.

/// Closed public error codes emitted on failed `TurnEnded` events and used by
/// probe/cache checks.
pub const AUTH_REQUIRED: &str = "auth_required";
pub const QUOTA_EXCEEDED: &str = "quota_exceeded";
pub const MODEL_UNAVAILABLE: &str = "model_unavailable";
pub const SESSION_RESET: &str = "session_reset";
pub const WORKSPACE_FAILED: &str = "workspace_failed";
pub const PROCESS_CRASHED: &str = "process_crashed";

const AUTH_NEEDLES: &[&str] = &[
    // Cursor CLI (current `agent` and legacy `cursor-agent`)
    "authentication required",
    "please run 'agent login'",
    "run 'agent login'",
    "agent login",
    "cursor-agent login",
    "cursor_api_key",
    "cursor_auth_token",
    // Claude Code
    "not logged in",
    "please run /login",
    "claude auth login",
    "authentication failed",
    "authentication_failed",
    "authentication_error",
    // Codex / OpenAI
    "access token could not be refreshed",
    "token_revoked",
    "token_invalidated",
    "refresh token was already used",
    "codex login",
    // Antigravity / Google / ACP
    "unauthenticated",
    "credentials expired",
    "agy login",
    // Generic OAuth / API key / HTTP 401
    "login required",
    "sign-in required",
    "sign in again",
    "re-authenticate",
    "auth failed",
    "unauthorized",
    "http 401",
    "status 401",
    "401 unauthorized",
    "token expired",
    "session expired",
    "invalid api key",
    "api key is invalid",
    "api key is missing",
    "api key not set",
    "api key is not set",
    "credentials or api key are invalid",
    "missing credentials",
    "credentials not found",
];

const QUOTA_NEEDLES: &[&str] = &[
    "insufficient_quota",
    "quota exceeded",
    "usage limit",
    "plan limit",
    "spending limit",
    "out of credits",
    "out of ai credits",
    "rate limit",
    "rate_limit",
    "rate-limit",
    "too many requests",
    "http 429",
    "status 429",
    "429 too many requests",
    "resource_exhausted",
    "payment required",
    "insufficient balance",
];

const MODEL_UNAVAILABLE_NEEDLES: &[&str] = &[
    "model is not available",
    "model_not_found",
    "unknown model",
    "unsupported model",
    "does not include access to the configured model",
    "usage not included in your plan",
];

const WORKSPACE_NEEDLES: &[&str] = &[
    "cannot create the agent workspace",
    "permission denied",
    "eacces",
    "eperm",
];

const SESSION_RESET_NEEDLES: &[&str] = &[
    "no rollout found",
    "codex resumed a different thread",
    "no conversation found with session id",
];

const CRASH_NEEDLES: &[&str] = &[
    "agent process exited",
    "stalled: no output",
    "broken pipe",
    "epipe",
];

fn contains_word_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let tlen = token.len();
    for (idx, _) in haystack.match_indices(token) {
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right = idx + tlen;
        let right_ok = right >= bytes.len() || !bytes[right].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Classify a runtime error message into a closed `error_code`, or `None` when
/// the failure does not match a known category.
///
/// Priority matters: auth / quota / model / workspace causes take precedence
/// over broader wrapper messages such as `"agent process exited: ..."` or
/// `"resume codex thread ...: 401 Unauthorized"`.
pub fn classify(msg: &str) -> Option<&'static str> {
    let lower = msg.to_ascii_lowercase();
    if AUTH_NEEDLES.iter().any(|n| lower.contains(n)) || contains_word_token(&lower, "401") {
        return Some(AUTH_REQUIRED);
    }
    if QUOTA_NEEDLES.iter().any(|n| lower.contains(n)) || contains_word_token(&lower, "429") {
        return Some(QUOTA_EXCEEDED);
    }
    if MODEL_UNAVAILABLE_NEEDLES.iter().any(|n| lower.contains(n)) {
        return Some(MODEL_UNAVAILABLE);
    }
    if WORKSPACE_NEEDLES.iter().any(|n| lower.contains(n)) {
        return Some(WORKSPACE_FAILED);
    }
    if SESSION_RESET_NEEDLES.iter().any(|n| lower.contains(n)) {
        return Some(SESSION_RESET);
    }
    if CRASH_NEEDLES.iter().any(|n| lower.contains(n)) {
        return Some(PROCESS_CRASHED);
    }
    None
}

/// Whether `msg` indicates missing, expired, or rejected credentials.
pub fn is_auth_error(msg: &str) -> bool {
    classify(msg) == Some(AUTH_REQUIRED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_real_cli_auth_errors() {
        let cases = [
            // Real Cursor CLI turn failure (2026-12-16)
            "Error: Authentication required. Please run 'agent login' first, or set CURSOR_API_KEY environment variable.",
            // Real Cursor CLI models probe failure (2026-12-16)
            "Error: Authentication required. Run 'agent login', pass --api-key/--auth-token, or set CURSOR_API_KEY/CURSOR_AUTH_TOKEN.",
            // Legacy cursor-agent message
            "cursor-agent login required",
            // Claude Code
            "Not logged in · Please run /login",
            "authentication_failed: OAuth token expired",
            // Codex
            "resume codex thread 01a2: 401 Unauthorized",
            "Your access token could not be refreshed because your refresh token was already used.",
            // Antigravity / Gemini CLI
            "UNAUTHENTICATED: credentials expired",
            "Run agy login to authenticate",
            "Gemini API key is missing or not configured.",
            // Wrapper text must not shadow auth root cause
            "agent process exited: Error: Authentication required. Please run 'agent login' first.",
        ];
        for msg in cases {
            assert_eq!(classify(msg), Some(AUTH_REQUIRED), "expected auth_required for: {msg}");
            assert!(is_auth_error(msg), "expected is_auth_error for: {msg}");
        }
    }

    #[test]
    fn classifies_other_known_categories_and_ignores_unknown() {
        assert_eq!(
            classify("HTTP 429 Too Many Requests: usage limit reached"),
            Some(QUOTA_EXCEEDED)
        );
        assert_eq!(
            classify("RESOURCE_EXHAUSTED: Out of AI credits"),
            Some(QUOTA_EXCEEDED)
        );
        assert_eq!(
            classify("selected model is not available on this computer"),
            Some(MODEL_UNAVAILABLE)
        );
        assert_eq!(
            classify("cannot create the agent workspace: EACCES"),
            Some(WORKSPACE_FAILED)
        );
        assert_eq!(
            classify("resume codex thread 01a2: no rollout found"),
            Some(SESSION_RESET)
        );
        assert_eq!(
            classify("agent process exited: signal 9"),
            Some(PROCESS_CRASHED)
        );
        // Transient network / timeout / 404 errors must not be misclassified as auth.
        assert_eq!(classify("cursor-agent models timed out after 30s"), None);
        assert_eq!(classify("NOT_FOUND (code 404): Requested entity was not found."), None);
        assert_eq!(classify("error 40100: custom non-auth code"), None);
    }
}
