//! #88 fast-cycle immunization DTOs. Producers (fusion-gateway advisor
//! escalations, fusion-cowork attribution, fusion-autotest failures,
//! fusion-agent-studio review rejections) feed error-pattern rules; session
//! assembly consumes matching rules as system-level constraints so the next
//! run is immune to the same pit without retraining. Boundary: producers
//! own signal capture and confidence numbers — fusion-memory owns rule
//! storage, dedup, demotion policy and the query surface. Zero model calls
//! (Rule 5): pattern hashing and ranking are deterministic.

use serde::{Deserialize, Serialize};

/// One immunization rule (write + read shape for the RPC pair).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImmunizationRule {
    /// Deterministic rule id: `immunize-<pattern_hash>` (stable across re-puts).
    pub id: String,
    /// FNV-1a 64 of the trimmed error_pattern (dedup key, per tenant).
    pub pattern_hash: String,
    /// Error-pattern descriptor (error code, failing artifact kind, repro signature).
    pub error_pattern: String,
    /// The resolution that broke the failure mode (advisor fix / review verdict).
    pub correct_resolution: String,
    /// Feeding producer (gateway-advisor / cowork-attribution / autotest / agent-studio).
    pub source_producer: String,
    /// Caller-supplied confidence 0..1 (memory never estimates, Rule 5).
    pub confidence: f64,
    /// Times the producer re-fed the same pattern (dedup increments).
    pub hit_count: u64,
    /// Times a run hit the same failure after this rule was retrieved.
    pub violation_count: u64,
    /// active | demoted.
    pub status: String,
    /// First-seen timestamp (epoch ms, engine-stamped).
    pub created_at: u64,
}

/// Put outcome: whether the pattern was new or deduped into an existing rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImmunizationPutOutcome {
    pub rule: ImmunizationRule,
    /// true = new rule inserted, false = deduped into the existing row
    /// (hit_count incremented; a demoted row is revived on fresh evidence).
    pub created: bool,
}
