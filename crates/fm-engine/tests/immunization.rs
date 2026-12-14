//! #88: fast-cycle immunization — producers feed error-pattern rules
//! (gateway advisor escalations / cowork attribution / autotest failures /
//! agent-studio review rejections), session assembly queries them as
//! system-level constraints. Dedup by pattern hash, violation feedback
//! loop, TTL + non-validation demotion, tenant isolation. Zero model calls.

use fm_core::{FusionMemoryEngine as _, ImmunizationRule};
use fm_embed::StubEmbedder;
use fm_engine::MemoryEngine;
use fm_persist::Persist;
use fm_store::LocalStore;
use std::sync::Arc;

fn setup() -> (MemoryEngine, Arc<Persist>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::open(dir.path(), 8).unwrap());
    let persist = Arc::new(Persist::open_in_memory().unwrap());
    let embedder: Arc<dyn fm_embed::Embedder> = Arc::new(StubEmbedder::new(8));
    (MemoryEngine::new(store, persist.clone(), embedder), persist)
}

fn rule(pattern: &str, resolution: &str, producer: &str, confidence: f64) -> ImmunizationRule {
    ImmunizationRule {
        id: String::new(),
        pattern_hash: String::new(),
        error_pattern: pattern.into(),
        correct_resolution: resolution.into(),
        source_producer: producer.into(),
        confidence,
        hit_count: 0,
        violation_count: 0,
        status: String::new(),
        created_at: 0,
    }
}

// Full cycle: put (two producers, dedup by pattern hash) -> query by
// signature (exact hash + token fallback, ranked hit_count) -> violation
// feedback to the auto-demote threshold -> rule leaves the active surface,
// stays auditable -> fresh producer evidence revives it.
#[tokio::test]
async fn immunization_full_cycle_put_query_violation_revive() {
    let (eng, _persist) = setup();
    let p1 = eng
        .immunization_put(
            rule(
                "E0308 mismatched types on cargo build",
                "annotate inferred float literals as f32",
                "gateway-advisor",
                0.9,
            ),
            "",
        )
        .await
        .unwrap();
    assert!(p1.created);
    assert!(p1.rule.id.starts_with("immunize-"));
    assert_eq!(p1.rule.hit_count, 1);

    // Same pattern from another producer: dedup, no new row, hit_count grows.
    let p2 = eng
        .immunization_put(
            rule(
                "E0308 mismatched types on cargo build",
                "annotate inferred float literals as f32",
                "agent-studio-review",
                0.8,
            ),
            "",
        )
        .await
        .unwrap();
    assert!(!p2.created);
    assert_eq!(p2.rule.id, p1.rule.id);
    assert_eq!(p2.rule.hit_count, 2);
    assert_eq!(p2.rule.source_producer, "agent-studio-review");

    // Recall before escalating: exact-hash path via the signature.
    let hits = eng
        .immunization_query(Some("E0308 mismatched types on cargo build"), 20, false, "")
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, p1.rule.id);
    assert_eq!(
        hits[0].correct_resolution,
        "annotate inferred float literals as f32"
    );
    // Token fallback still matches a related signature fragment.
    let fuzzy = eng
        .immunization_query(Some("cargo build failure"), 20, false, "")
        .await
        .unwrap();
    assert_eq!(fuzzy.len(), 1);

    // Violation feedback: three strikes (policy default) auto-demote.
    for i in 1..=3 {
        let r = eng
            .immunization_violation("E0308 mismatched types on cargo build", "")
            .await
            .unwrap();
        assert_eq!(r.violation_count, i);
        if i < 3 {
            assert_eq!(r.status, "active");
        } else {
            assert_eq!(r.status, "demoted");
        }
    }
    let active = eng
        .immunization_query(Some("E0308 mismatched types on cargo build"), 20, false, "")
        .await
        .unwrap();
    assert!(
        active.is_empty(),
        "demoted rule leaves the constraint surface"
    );
    let all = eng
        .immunization_query(Some("E0308 mismatched types on cargo build"), 20, true, "")
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].status, "demoted");

    // Fresh evidence from a producer revives the rule (dedup, no new row).
    let revived = eng
        .immunization_put(
            rule(
                "E0308 mismatched types on cargo build",
                "annotate inferred float literals as f32 (verified twice)",
                "gateway-advisor",
                0.95,
            ),
            "",
        )
        .await
        .unwrap();
    assert!(!revived.created);
    assert_eq!(revived.rule.status, "active");
    assert_eq!(revived.rule.hit_count, 3);
    assert_eq!(
        revived.rule.violation_count, 3,
        "history preserved on revive"
    );

    // Explicit demotion is idempotent.
    let d1 = eng
        .immunization_demote("E0308 mismatched types on cargo build", "")
        .await
        .unwrap();
    assert_eq!(d1.status, "demoted");
    let d2 = eng
        .immunization_demote("E0308 mismatched types on cargo build", "")
        .await
        .unwrap();
    assert_eq!(d2.id, d1.id);
}

// Ranking: hit_count DESC then recency DESC, bounded by limit; tenant
// isolation; validation fails closed; unknown patterns are NotFound.
#[tokio::test]
async fn ranking_tenant_isolation_and_fail_closed() {
    let (eng, persist) = setup();
    // Three patterns, hit_count 1/2/3 via re-put dedup.
    for (pattern, hits) in [
        ("rule-alpha timeout", 1),
        ("rule-beta OOM batch", 2),
        ("rule-gamma deadlock", 3),
    ] {
        for i in 0..hits {
            let r = eng
                .immunization_put(
                    rule(
                        pattern,
                        &format!("resolution-{pattern}-{i}"),
                        "autotest",
                        0.7,
                    ),
                    "",
                )
                .await
                .unwrap();
            assert_eq!(r.rule.hit_count, (i + 1) as u64);
        }
    }
    let top = eng.immunization_query(None, 2, false, "").await.unwrap();
    assert_eq!(top.len(), 2);
    assert_eq!(top[0].error_pattern, "rule-gamma deadlock");
    assert_eq!(top[1].error_pattern, "rule-beta OOM batch");

    // Tenant isolation: same pattern in tenant B is a separate rule.
    eng.immunization_put(rule("rule-alpha timeout", "res", "cowork", 0.5), "tenant-b")
        .await
        .unwrap();
    let for_b = eng
        .immunization_query(Some("rule-alpha timeout"), 20, false, "tenant-b")
        .await
        .unwrap();
    assert_eq!(for_b.len(), 1);
    let for_a = eng
        .immunization_query(Some("rule-alpha timeout"), 20, false, "")
        .await
        .unwrap();
    assert_eq!(for_a.len(), 1);

    // Validation fails closed.
    let err = eng
        .immunization_put(rule("  ", "res", "gateway", 0.5), "")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("non-empty"), "{err}");
    let err = eng
        .immunization_put(rule("p", "res", "gateway", 1.5), "")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("[0,1]"), "{err}");
    let err = eng
        .immunization_query(None, 0, false, "")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("limit must be 1..=200"), "{err}");
    let err = eng
        .immunization_violation("never-seen pattern", "")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no rule for pattern"), "{err}");

    // TTL demotion at the persist layer (policy env is process-global, so
    // the lazy sweep itself is exercised with explicit bounds). now is set
    // far beyond real epoch-ms stamps so ttl_ms=0 expires everything.
    let n = persist
        .immunization_demote_expired("tenant-b", u64::MAX / 2, 0, 999)
        .unwrap();
    assert_eq!(n, 1, "ttl_ms=0 expires immediately");
    let for_b_after = eng
        .immunization_query(Some("rule-alpha timeout"), 20, false, "tenant-b")
        .await
        .unwrap();
    assert!(for_b_after.is_empty());
}
