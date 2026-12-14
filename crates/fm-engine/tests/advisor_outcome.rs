//! #86: advisor outcome writeback contract — gateway advisor escalations
//! remembered through the EXISTING surface (no new RPC). Episode-level:
//! commit (Episodic) with free-form metadata carrying the error-pattern
//! descriptor, recall via retrieve. Cross-episode: distill_lessons
//! (failure_mode = error pattern) -> promote_guideline ->
//! evaluate_guideline (the outcome-verification flag = regression-tax
//! gate) -> list_guidelines pre-escalation recall. Decay/forgetting apply
//! automatically (covered by the v1.4.2 ablation suites).

use fm_core::{FusionMemoryEngine as _, Interaction, MemoryType, RetrieveQuery, ToolCall, Turn};
use fm_embed::StubEmbedder;
use fm_engine::MemoryEngine;
use fm_persist::Persist;
use fm_store::LocalStore;
use std::sync::Arc;

fn setup() -> MemoryEngine {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::open(dir.path(), 8).unwrap());
    let persist = Arc::new(Persist::open_in_memory().unwrap());
    let embedder: Arc<dyn fm_embed::Embedder> = Arc::new(StubEmbedder::new(8));
    MemoryEngine::new(store, persist, embedder)
}

// Advisor outcome = metadata-only turn content: pattern descriptor,
// root-cause summary, applied-fix summary, verification flag. No raw
// prompt/completion payloads by construction (egress-safe rule).
fn advisor_outcome(
    session: &str,
    ix_id: &str,
    error_code: &str,
    fix: &str,
    verified: bool,
) -> Interaction {
    Interaction {
        id: ix_id.into(),
        session_id: session.into(),
        tenant: String::new(),
        namespace: String::new(),
        namespace_key: String::new(),
        turns: vec![Turn {
            turn_idx: 0,
            user_message: format!("escalation: {error_code}"),
            assistant_message: format!("advisor fix applied: {fix}"),
            tool_calls: vec![ToolCall {
                name: "advisor.escalate".into(),
                args: serde_json::json!({"error_code": error_code}),
                result_summary: fix.into(),
            }],
        }],
        timestamp: 1,
        owner: None,
        metadata: serde_json::json!({
            "error_code": error_code,
            "artifact_kind": "compile",
            "repro_signature": "cargo build -> E0308 mismatched types",
            "advisor_root_cause": "generic into() over an inferred float",
            "advisor_fix": fix,
            "outcome_verified": verified,
            "memory_type": "advisor_outcome"
        }),
    }
}

// Write + recall round-trip on the existing surface: commit lands
// Episodic rows with the descriptor round-tripping in metadata;
// retrieve by the error signature hits the prior fix before a second
// advisor round-trip.
#[tokio::test]
async fn write_recall_round_trip_metadata_only() {
    let eng = setup();
    let ids = eng
        .commit_episodic_memory(
            "gw-s1",
            &advisor_outcome(
                "gw-s1",
                "ix-e1",
                "E0308",
                "annotate the literal as f32",
                true,
            ),
        )
        .await
        .unwrap();
    assert_eq!(ids.len(), 1);

    let q = RetrieveQuery::new("E0308 mismatched types compile escalation", 5, 4096);
    let ctx = eng.retrieve_context(&q).await.unwrap();
    assert!(!ctx.blocks.is_empty(), "prior fix must be recallable");
    assert!(ctx
        .blocks
        .iter()
        .any(|b| b.turns_text.contains("annotate the literal as f32")));

    // The pattern descriptor round-trips in CONTENT (MemoryItem carries no
    // free-form metadata field — interaction metadata only steers commit
    // behavior). Content stays metadata-only: structured summaries, never
    // raw prompt/completion payloads.
    let item = eng.get_memory(ids[0].as_str()).await.unwrap().unwrap();
    assert_eq!(item.memory_type, MemoryType::Episodic);
    assert!(item.content.contains("E0308"));
    assert!(item.content.contains("annotate the literal as f32"));
    assert!(item.content.contains("advisor fix applied"));
    assert!(!item.content.contains("raw prompt body"));
}

// Cross-episode recall: same error pattern across sessions merges into a
// per-mode guideline; the outcome-verification flag is the regression-tax
// gate — net gain > 0 goes live, regressions eating the gain are rejected
// and never injected pre-escalation.
#[tokio::test]
async fn guideline_pipeline_is_the_verified_recall_surface() {
    let eng = setup();
    eng.distill_lessons(
        vec![
            fm_core::DistillEpisode {
                episode_id: "gw-s1".into(),
                session_id: "gw-s1".into(),
                failure_mode: "E0308".into(),
                lesson: "advisor fix: annotate inferred float literals as f32".into(),
            },
            fm_core::DistillEpisode {
                episode_id: "gw-s2".into(),
                session_id: "gw-s2".into(),
                failure_mode: "E0308".into(),
                lesson: "advisor fix: add explicit turbofish on collect::<Vec<_>>()".into(),
            },
        ],
        "",
    )
    .await
    .unwrap();
    let entry = eng.promote_guideline("E0308", None, "").await.unwrap();
    assert_eq!(entry.status, "trial");
    assert_eq!(entry.merge_count, 2);

    // Outcome verified on the local model: net gain > 0 -> live, and the
    // harness sees it before escalating again.
    let v = eng
        .evaluate_guideline(&entry.id, 0.9, 0.5, 0.1, "")
        .await
        .unwrap();
    assert_eq!(v.status, "live");
    assert!((v.net_gain - 0.3).abs() < 1e-9);
    let live = eng.list_guidelines(Some("live"), 50, "").await.unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].failure_mode, "E0308");

    // Outcome NOT verified: regressions eat the gain -> rejected, hidden
    // from the live recall surface (no repeat of a fix that did not hold).
    eng.distill_lessons(
        vec![fm_core::DistillEpisode {
            episode_id: "gw-s3".into(),
            session_id: "gw-s3".into(),
            failure_mode: "OOM-batch".into(),
            lesson: "advisor fix: double the batch size".into(),
        }],
        "",
    )
    .await
    .unwrap();
    let bad = eng.promote_guideline("OOM-batch", None, "").await.unwrap();
    let v = eng
        .evaluate_guideline(&bad.id, 0.8, 0.7, 0.2, "")
        .await
        .unwrap();
    assert_eq!(v.status, "rejected");
    assert!(eng
        .list_guidelines(Some("live"), 50, "")
        .await
        .unwrap()
        .iter()
        .all(|g| g.failure_mode != "OOM-batch"));
}
