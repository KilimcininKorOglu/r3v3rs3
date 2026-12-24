//! Security features: threat detection, auto-quarantine, and rate control.

pub mod ban;
pub mod credential_attempts;
pub mod login_attempts;
pub mod quarantine;
pub use quarantine::AutoQuarantineTracker;
