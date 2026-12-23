//! FM-4 (industry survey 2026-12-23): per-retrieval signal breakdown.
//! Each ContextBlock carries the fused signal components of its best-scoring
//! turn (cosine / bm25 / graph_affinity / freshness / validity) so callers and
//! the governance surface can see WHY a block ranked where it did. Absent on
//! legacy wire shapes (skip_serializing_if None). Zero model calls (Rule 5).

use std::sync::Arc;

use fm_core::{FusionMemoryEngine as _, Interaction, MemoryItem, MemoryType, RetrieveQuery, Turn};
use fm_embed::{vector_id_from_ulid, StubEmbedder};
use fm_engine::MemoryEngine;
use fm_persist::Persist;
use fm_store::LocalStore;

const DIM: usize = 32;

fn setup() -> (MemoryEngine, Arc<Persist>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::open(dir.path().join("store"), DIM).unwrap());
    let persist = Arc::new(Persist::open_in_memory().unwrap());
    let embedder: Arc<dyn fm_embed::Embedder> = Arc::new(StubEmbedder::new(DIM));
    let engine = MemoryEngine::new(store, persist.clone(), embedder);
    (engine, persist)
}

/// Semantic hit: KNN arm candidate — cosine > 0, validity 1.0 (no window).
#[tokio::test]
async fn breakdown_on_semantic_hit() {
    let (engine, persist) = setup();
    let content = "The deployment window for ci-runner is Friday 22:00.";
    let mut m = MemoryItem::new_turn_skeleton(
        "m1".into(),
        "ix-m1".into(),
        0,
        "sess-m1".into(),
        String::new(),
        MemoryType::Episodic,
        content.into(),
        1000,
    );
    m.entities_pending = false;
    m.vector_ref = vector_id_from_ulid("m1").to_string();
    let vec = engine.embedder().embed(content).await.unwrap();
    engine
        .store()
        .insert_vector(vector_id_from_ulid("m1"), &vec)
        .unwrap();
    persist.put_memory(&m).unwrap();

    let q = RetrieveQuery::new("deployment window ci-runner", 5, 4000);
    let ctx = engine.retrieve_context(&q).await.unwrap();
    let block = ctx
        .blocks
        .iter()
        .find(|b| b.interaction_id == "ix-m1")
        .expect("block must be retrieved");
    let bd = block
        .signal_breakdown
        .as_ref()
        .expect("retrieved block must carry signal breakdown");
    assert!(
        bd.cosine != 0.0 && bd.cosine.abs() <= 1.0,
        "KNN arm must contribute a real cosine (StubEmbedder hash vectors
        can be negative), got {bd:?}"
    );
    assert!(
        (0.0..=1.0).contains(&bd.validity),
        "validity in [0,1], got {}",
        bd.validity
    );
    assert!(
        (0.0..=1.0).contains(&bd.freshness),
        "freshness in [0,1], got {}",
        bd.freshness
    );
}

/// Lexical-only hit (FTS arm, cosine 0): bm25 > 0, cosine == 0 — proves the
/// breakdown reflects the actual winning signal, not a constant.
#[tokio::test]
async fn breakdown_on_lexical_only_hit() {
    let (engine, _persist) = setup();
    // Long pseudorandom-ish haystack to push the needle out of the KNN window.
    let filler: String = (0..600)
        .map(|i| {
            let x = (i * 2654435761u64) % 97;
            (b'a' + (x as u8 % 26)) as char
        })
        .collect();
    let ix = Interaction {
        id: "ix-lex".into(),
        session_id: "sess-lex".into(),
        tenant: String::new(),
        namespace: String::new(),
        namespace_key: String::new(),
        turns: vec![
            Turn {
                turn_idx: 0,
                user_message: filler,
                assistant_message: String::new(),
                tool_calls: vec![],
            },
            Turn {
                turn_idx: 1,
                user_message: "The foomatic printer spooler quota is ZZ-99-QQ.".into(),
                assistant_message: String::new(),
                tool_calls: vec![],
            },
        ],
        timestamp: 0,
        owner: None,
        metadata: Default::default(),
    };
    engine
        .commit_episodic_memory(&ix.session_id, &ix)
        .await
        .unwrap();

    // Query with the rare code token: lexical path must catch it.
    let q = RetrieveQuery::new("ZZ-99-QQ spooler quota", 5, 4000);
    let ctx = engine.retrieve_context(&q).await.unwrap();
    let block = ctx
        .blocks
        .iter()
        .find(|b| b.interaction_id == "ix-lex")
        .expect("lexical hit must retrieve the block");
    let bd = block
        .signal_breakdown
        .as_ref()
        .expect("retrieved block must carry signal breakdown");
    assert!(
        bd.bm25 > 0.0,
        "FTS-hit block must have nonzero bm25, got {bd:?}"
    );
    assert!(
        (0.0..=1.0).contains(&bd.validity),
        "validity in [0,1], got {}",
        bd.validity
    );
}

/// With an as_of instant pinning validity, the breakdown must reflect the
/// snapshot validity factor, not the live one.
#[tokio::test]
async fn breakdown_reflects_as_of_validity() {
    let (engine, persist) = setup();
    let content = "The staging token for vpn-gateway is tok-11.";
    let mut m = MemoryItem::new_turn_skeleton(
        "m2".into(),
        "ix-m2".into(),
        0,
        "sess-m2".into(),
        String::new(),
        MemoryType::Episodic,
        content.into(),
        1000,
    );
    m.entities_pending = false;
    m.vector_ref = vector_id_from_ulid("m2").to_string();
    m.valid_until = Some(2000);
    let vec = engine.embedder().embed(content).await.unwrap();
    engine
        .store()
        .insert_vector(vector_id_from_ulid("m2"), &vec)
        .unwrap();
    persist.put_memory(&m).unwrap();

    // Live: expired (valid_until 2000 < now) → validity factor 0.1.
    let q = RetrieveQuery::new("staging token vpn-gateway", 5, 4000);
    let ctx = engine.retrieve_context(&q).await.unwrap();
    let live_bd = ctx
        .blocks
        .iter()
        .find(|b| b.interaction_id == "ix-m2")
        .expect("live read must surface degraded-but-present block")
        .signal_breakdown
        .expect("breakdown present");
    assert!(
        (live_bd.validity - 0.1).abs() < 1e-9,
        "expired validity factor must be 0.1, got {}",
        live_bd.validity
    );

    // as_of inside the window: validity 1.0 at the pinned clock.
    let mut q = RetrieveQuery::new("staging token vpn-gateway", 5, 4000);
    q.as_of = Some(1500);
    let ctx = engine.retrieve_context(&q).await.unwrap();
    let bd = ctx
        .blocks
        .iter()
        .find(|b| b.interaction_id == "ix-m2")
        .expect("as_of inside window must surface block")
        .signal_breakdown
        .expect("breakdown present");
    assert!(
        (bd.validity - 1.0).abs() < 1e-9,
        "as_of validity must be 1.0 inside window, got {}",
        bd.validity
    );
}
