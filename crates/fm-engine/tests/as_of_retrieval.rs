//! FM-2 (industry survey 2026-12-23): as-of (point-in-time) retrieval.
//! `RetrieveQuery.as_of` pins the scoring clock (freshness + validity windows
//! evaluate at the caller-supplied instant) and filters candidates to facts
//! that already existed at that instant: recorded_at (bi-temporal; falls back
//! to created_timestamp) <= as_of, and validity windows not yet open at as_of
//! are excluded (future facts must not surface). No as_of = live behavior,
//! unchanged.

use std::sync::Arc;

use fm_core::{FusionMemoryEngine as _, MemoryItem, MemoryType, RetrieveQuery};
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

async fn put_fact(
    engine: &MemoryEngine,
    persist: &Arc<Persist>,
    id: &str,
    content: &str,
    created: u64,
    recorded_at: Option<u64>,
    valid_from: Option<u64>,
) {
    let mut m = MemoryItem::new_turn_skeleton(
        id.to_string(),
        format!("ix-{id}"),
        0,
        format!("sess-{id}"),
        String::new(),
        MemoryType::Episodic,
        content.to_string(),
        created,
    );
    m.entities_pending = false;
    m.vector_ref = vector_id_from_ulid(id).to_string();
    m.recorded_at = recorded_at;
    m.valid_from = valid_from;
    let vec = engine.embedder().embed(content).await.unwrap();
    engine
        .store()
        .insert_vector(vector_id_from_ulid(id), &vec)
        .unwrap();
    persist.put_memory(&m).unwrap();
}

fn query(text: &str, as_of: Option<u64>) -> RetrieveQuery {
    let mut q = RetrieveQuery::new(text, 5, 4000);
    q.as_of = as_of;
    q
}

/// Facts recorded after the as_of instant did not exist yet — they must not
/// surface in a point-in-time read, while a live read shows both.
#[tokio::test]
async fn as_of_hides_later_recorded_facts() {
    let (engine, persist) = setup();
    put_fact(
        &engine,
        &persist,
        "fact-a",
        "The wifi password for lab-router is alpha-1.",
        1000,
        Some(1000),
        None,
    )
    .await;
    put_fact(
        &engine,
        &persist,
        "fact-b",
        "The wifi password for lab-router is beta-2.",
        5000,
        Some(5000),
        None,
    )
    .await;

    let q = query("wifi password lab-router", Some(2000));
    let ctx = engine.retrieve_context(&q).await.unwrap();
    let ids: Vec<&str> = ctx
        .blocks
        .iter()
        .map(|b| b.interaction_id.as_str())
        .collect();
    assert!(
        ids.contains(&"ix-fact-a"),
        "as_of=2000 must surface fact recorded at 1000, got {ids:?}"
    );
    assert!(
        !ids.contains(&"ix-fact-b"),
        "as_of=2000 must hide fact recorded at 5000, got {ids:?}"
    );

    // Live read (no as_of): both facts retrievable, newer first.
    let q = query("wifi password lab-router", None);
    let ctx = engine.retrieve_context(&q).await.unwrap();
    let ids: Vec<&str> = ctx
        .blocks
        .iter()
        .map(|b| b.interaction_id.as_str())
        .collect();
    assert!(
        ids.contains(&"ix-fact-a") && ids.contains(&"ix-fact-b"),
        "live read must surface both facts, got {ids:?}"
    );
    assert_eq!(
        ctx.blocks[0].interaction_id, "ix-fact-b",
        "live read ranks the newer fact first"
    );
}

/// recorded_at absent (legacy rows) falls back to created_timestamp for the
/// existence filter.
#[tokio::test]
async fn as_of_falls_back_to_created_timestamp() {
    let (engine, persist) = setup();
    put_fact(
        &engine,
        &persist,
        "legacy",
        "The ssh key for backup-nas is key-77.",
        900,
        None,
        None,
    )
    .await;

    let q = query("ssh key backup-nas", Some(500));
    let ctx = engine.retrieve_context(&q).await.unwrap();
    assert!(
        ctx.blocks.is_empty(),
        "as_of=500 predates created_timestamp=900, must hide the fact"
    );

    let q = query("ssh key backup-nas", Some(1500));
    let ctx = engine.retrieve_context(&q).await.unwrap();
    assert!(
        ctx.blocks.iter().any(|b| b.interaction_id == "ix-legacy"),
        "as_of=1500 postdates created_timestamp=900, must surface the fact"
    );
}

/// Validity window not yet open at the as_of instant → future fact must not
/// surface (snapshot of validity_of == 0.0 rule at the pinned clock).
#[tokio::test]
async fn as_of_excludes_facts_whose_validity_has_not_started() {
    let (engine, persist) = setup();
    put_fact(
        &engine,
        &persist,
        "future-fact",
        "The maintenance code for door-lock is mm-42.",
        1000,
        Some(1000),
        Some(3000),
    )
    .await;

    let q = query("maintenance code door-lock", Some(2000));
    let ctx = engine.retrieve_context(&q).await.unwrap();
    assert!(
        ctx.blocks.is_empty(),
        "as_of=2000: valid_from=3000 not yet open, must hide the fact"
    );

    let q = query("maintenance code door-lock", Some(4000));
    let ctx = engine.retrieve_context(&q).await.unwrap();
    assert!(
        ctx.blocks
            .iter()
            .any(|b| b.interaction_id == "ix-future-fact"),
        "as_of=4000: window open, fact must surface"
    );
}
