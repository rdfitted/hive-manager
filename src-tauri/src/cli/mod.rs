// CLI registry module - infrastructure for future CLI management features
pub mod agent_store;
pub mod folder_trust;
pub(crate) mod env_path;
pub mod health;
pub mod model_preferences;
mod registry;
pub mod tier_ladder;

pub use registry::{CliBehavior, CliRegistry};
pub use tier_ladder::{
    resolve_tier_ladder, ProviderTierLadder, ResolvedTier, ResolvedTierLadder, TierLadder,
    TierLadderResolutionIssue, TierLadderResolutionIssueKind, TierLadderSource,
};
