mod agent;
pub mod exit_hook;
mod gearshift;
pub mod kv_cache;
pub mod limits;
mod loop_guard;
mod media;
pub mod substrate;

pub use agent::{
    AgentConfig, AgentEvent, AgentLoop, TURN_CANCELLED_ERR, TURN_CANCEL_UNCONFIRMED_PREFIX,
};
pub use gearshift::{EffortMode, ModelRoute};
pub use kv_cache::{KvCacheMiss, KvCacheMissReason, KvCacheMonitor, PromptShape, TailGapModel};
pub use loop_guard::{call_signature, StaleRepeat};
pub use media::{load_media_attachments, MediaAttachments};

#[cfg(test)]
mod tests;
