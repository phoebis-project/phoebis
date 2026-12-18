//! The models request head of the one Claude Code release the profile records, used by the catalog cache's own
//! discovery calls. The capture of that build on 2026-12-18, its client runs on the model `claude-fable-5-2`, sent no
//! models read, and the agent is the `claude-code/<version>` one that its profile and roles reads carry.

pub const MODELS_TARGET: &str = "/v1/models?limit=1000";
pub const MODELS_USER_AGENT: &str = crate::READ_USER_AGENT;
