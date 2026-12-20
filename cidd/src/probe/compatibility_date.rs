//! The Workers API compatibility date the probe sends, alone in its own file so that the leak scan's
//! allow line (`.leak-allow`, per file and kind) names exactly this value and `probe.rs` stays scanned.

/// A fixed value of the Cloudflare Workers API (the runtime behaviour the probe's script is written
/// against), not the date of anything that happened here.
pub(super) const COMPATIBILITY_DATE: &str = "2026-12-01";
