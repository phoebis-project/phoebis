//! The models request head of the one Claude Code release the profile records, used by the catalog cache's own
//! discovery calls. Build 2.1.352 sends `GET /v1/models?limit=1000` as its gateway model discovery, under
//! `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1` with an `ANTHROPIC_AUTH_TOKEN` or an API key. A run of the build
//! under that variable, with `ANTHROPIC_BASE_URL` at a loopback listener, carried `User-Agent: claude-code/2.1.352`,
//! the agent of its profile and roles reads. The capture scripts under `scripts/` set no such variable, and their
//! captures hold no models read.

pub const MODELS_TARGET: &str = "/v1/models?limit=1000";
pub const MODELS_USER_AGENT: &str = crate::READ_USER_AGENT;
