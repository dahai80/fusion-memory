//! SQLite schema DDL。PRD §4.3, §8.4。

pub const PRAGMA_WAL: &str = "PRAGMA journal_mode=WAL";
pub const PRAGMA_BUSY: &str = "PRAGMA busy_timeout=5000";
pub const PRAGMA_SYNC: &str = "PRAGMA synchronous=NORMAL";
pub const PRAGMA_FK: &str = "PRAGMA foreign_keys=ON";

pub const MEMORY_ITEM_DDL: &str = "\
CREATE TABLE IF NOT EXISTS memory_item (\
  id TEXT PRIMARY KEY,\
  interaction_id TEXT NOT NULL,\
  turn_idx INTEGER NOT NULL,\
  session_id TEXT NOT NULL,\
  tenant TEXT NOT NULL DEFAULT '',\
  memory_type TEXT NOT NULL,\
  tier TEXT NOT NULL,\
  content TEXT NOT NULL,\
  vector_ref TEXT NOT NULL DEFAULT '',\
  weight REAL NOT NULL,\
  access_count INTEGER NOT NULL DEFAULT 0,\
  last_accessed_timestamp INTEGER NOT NULL,\
  created_timestamp INTEGER NOT NULL,\
  provenance TEXT,\
  tombstone INTEGER NOT NULL DEFAULT 0,\
  entities_pending INTEGER NOT NULL DEFAULT 1,\
  entities_json TEXT NOT NULL DEFAULT '[]',\
  namespace TEXT NOT NULL DEFAULT '',\
  namespace_key TEXT NOT NULL DEFAULT '',\
  valid_from INTEGER,\
  valid_until INTEGER,\
  confidence REAL,\
  sources_json TEXT NOT NULL DEFAULT '[]',\
  owner TEXT,\
  stale_sources_json TEXT NOT NULL DEFAULT '[]',\
  guideline_status TEXT,\
  failure_mode TEXT,\
  merge_count INTEGER NOT NULL DEFAULT 0,\
  recorded_at INTEGER\
)";

pub const MEMORY_ITEM_DDL_INSERT: &str = "\
INSERT OR REPLACE INTO memory_item(\
  id,interaction_id,turn_idx,session_id,tenant,memory_type,tier,content,vector_ref,weight,\
  access_count,last_accessed_timestamp,created_timestamp,provenance,tombstone,entities_pending,entities_json,\
  namespace,namespace_key,valid_from,valid_until,confidence,sources_json,owner,\
  scope,authority,persistence,admission_json,stale_sources_json,\
  guideline_status,failure_mode,merge_count,recorded_at\
) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33)";

pub const MEMORY_ITEM_DDL_SELECT_BY_ID: &str = "SELECT * FROM memory_item WHERE id=?1";

pub const ENTITY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS entity (\
  id TEXT PRIMARY KEY,\
  name TEXT NOT NULL,\
  aliases TEXT NOT NULL DEFAULT '[]',\
  entity_type TEXT NOT NULL\
)";

pub const MEMORY_ENTITY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS memory_entity (\
  memory_id TEXT NOT NULL,\
  entity_id TEXT NOT NULL,\
  PRIMARY KEY (memory_id, entity_id),\
  FOREIGN KEY (memory_id) REFERENCES memory_item(id) ON DELETE CASCADE,\
  FOREIGN KEY (entity_id) REFERENCES entity(id) ON DELETE CASCADE\
)";

// PRD §9.2 Kuzu 替代方案 (裁定 2026-08-26: Kuzu 无 Rust binding, 换 SQLite 递归 CTE)。
// relation 表存实体间关系边; graph_affinity 用 WITH RECURSIVE 做 N-hop 遍历。
pub const RELATION_DDL: &str = "\
CREATE TABLE IF NOT EXISTS relation (\
  src TEXT NOT NULL,\
  dst TEXT NOT NULL,\
  rel_type TEXT NOT NULL,\
  weight REAL NOT NULL DEFAULT 1.0,\
  rule_priority INTEGER NOT NULL DEFAULT 0,\
  first_seen INTEGER NOT NULL DEFAULT 0,\
  PRIMARY KEY (src, dst, rel_type)\
)";

pub const CONSOLIDATION_LOG_DDL: &str = "\
CREATE TABLE IF NOT EXISTS consolidation_log (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  started_at INTEGER NOT NULL,\
  elapsed_ms INTEGER NOT NULL,\
  dropped INTEGER NOT NULL,\
  promoted INTEGER NOT NULL,\
  merged INTEGER NOT NULL,\
  summarized INTEGER NOT NULL,\
  reextracted INTEGER NOT NULL,\
  reconciled INTEGER NOT NULL\
)";

pub const MERGE_LOG_DDL: &str = "\
CREATE TABLE IF NOT EXISTS merge_log (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  at INTEGER NOT NULL,\
  source_id TEXT NOT NULL,\
  target_id TEXT NOT NULL,\
  reason TEXT NOT NULL\
)";

pub const RECONCILE_REPORT_DDL: &str = "\
CREATE TABLE IF NOT EXISTS reconcile_report (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  at INTEGER NOT NULL,\
  memory_id TEXT NOT NULL,\
  stage TEXT NOT NULL,\
  error TEXT NOT NULL\
)";

pub const WOP_LOG_DDL: &str = "\
CREATE TABLE IF NOT EXISTS wop_log (\
  seq INTEGER PRIMARY KEY AUTOINCREMENT,\
  op TEXT NOT NULL,\
  payload TEXT NOT NULL,\
  at INTEGER NOT NULL\
)";

// P1-3: 持久化审计日志 — 核心路径 (commit/retrieve/consolidate/delete) 的 who/when/what。
// actor=调用方标识 (commit 用 session_id, 其余 "system"/RPC origin); action=动作;
// target_id=操作对象 id; detail=自由文本 (如 retrieve query 摘要)。
pub const AUDIT_LOG_DDL: &str = "\
CREATE TABLE IF NOT EXISTS audit_log (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  at INTEGER NOT NULL,\
  actor TEXT NOT NULL,\
  action TEXT NOT NULL,\
  target_id TEXT NOT NULL,\
  detail TEXT NOT NULL\
)";

// HARN-001: interaction-level metadata (quarantined/origin/scan_rules) — one
// row per interaction, written at commit, read back on retrieval. Encrypted at
// rest like other free-text fields. CREATE TABLE IF NOT EXISTS = idempotent on
// legacy DBs (no ALTER, no user_version bump needed).
pub const INTERACTION_META_DDL: &str = "\
CREATE TABLE IF NOT EXISTS interaction_meta (\
  interaction_id TEXT PRIMARY KEY,\
  tenant TEXT NOT NULL DEFAULT '',\
  metadata TEXT NOT NULL\
)";

pub const INDEX_INTERACTION: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_interaction ON memory_item(interaction_id)";
pub const INDEX_SESSION: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_session ON memory_item(session_id)";
pub const INDEX_TIER: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_tier ON memory_item(tier, tombstone)";
pub const INDEX_WOP_SEQ: &str = "\
CREATE INDEX IF NOT EXISTS idx_wop_at ON wop_log(at)";

// §1.15: memory_entity(entity_id) 索引 — audit_by_entities 的 IN(entity_id...) join 走此索引而非全表扫。
// PK (memory_id, entity_id) 只对 memory_id 前缀有效, entity_id 反查需单独索引。
pub const INDEX_MEMORY_ENTITY_EID: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_entity_eid ON memory_entity(entity_id)";

// §1.3: memory_item(vector_ref) 索引 — retrieve_context 按 KNN 命中的 vector_ref 集合
// 定向 SELECT ... WHERE vector_ref IN (...) 走此索引, 替代旧版 list_all 全表扫 + HashMap。
// 旧版每 retrieve 加载全部非 tombstone 行 clone 进 HashMap 仅为查 ~10 个 KNN 命中, 10k 记忆 ≈ 2MB/次。
pub const INDEX_MEMORY_VECTOR_REF: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_vector_ref ON memory_item(vector_ref)";

// #16: tenant 索引 — 多租户按 tenant 过滤的查询走此索引。
pub const INDEX_MEMORY_TENANT: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_tenant ON memory_item(tenant, tombstone)";

// issue #21: namespace 索引 — 作用域检索/调度按 (namespace, namespace_key) 过滤走此索引。
pub const INDEX_MEMORY_NAMESPACE: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_namespace ON memory_item(namespace, namespace_key, tombstone)";

// M1 #39: FTS5 keyword index over memory_item content (standalone virtual table).
// trigram tokenizer — substring matching, works for CJK text (unicode61 would only
// match whole space-delimited tokens, useless for Chinese). mem_id UNINDEXED joins
// back to memory_item for tenant/namespace/tombstone filtering at query time.
// B-1 interaction: content is ciphertext (enc:v1:) when field cipher is active —
// such rows are NOT indexed (backfill skips them, put paths skip them, fts_search
// returns empty in cipher mode). No plaintext tokens on disk in encrypted deployments.
// M8 #49: 内容修订历史 — put_memory 内容变化时把旧内容快照进此表 (audit_log 之外的版本层)。
pub const MEMORY_REVISION_DDL: &str = "\
CREATE TABLE IF NOT EXISTS memory_revision (\
  rev INTEGER PRIMARY KEY AUTOINCREMENT,\
  memory_id TEXT NOT NULL,\
  content TEXT NOT NULL,\
  reason TEXT NOT NULL DEFAULT '',\
  at INTEGER NOT NULL\
)";
pub const INDEX_MEMORY_REVISION_MID: &str = "\
CREATE INDEX IF NOT EXISTS idx_memory_revision_mid ON memory_revision(memory_id, rev)";

// #58: agent 间显式读授权 (grantor_key 授权 grantee_key 读 agent 命名空间)。
pub const SHARE_GRANT_DDL: &str = "\
CREATE TABLE IF NOT EXISTS share_grant (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  grantor_key TEXT NOT NULL,\
  grantee_key TEXT NOT NULL,\
  namespace TEXT NOT NULL DEFAULT 'agent',\
  created_at INTEGER NOT NULL,\
  UNIQUE(grantor_key, grantee_key, namespace)\
)";
pub const INDEX_SHARE_GRANT_GRANTEE: &str = "\
CREATE INDEX IF NOT EXISTS idx_share_grant_grantee ON share_grant(grantee_key, namespace)";

pub const MEMORY_FTS_DDL: &str = "\
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(\
content, mem_id UNINDEXED, tokenize='trigram'\
)";

// #68 B4: net-value ledger — one row per recorded op cost. tax/benefit are
// caller-supplied (harness measures; memory never estimates).
pub const OP_LEDGER_DDL: &str = "\
CREATE TABLE IF NOT EXISTS op_ledger (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  at INTEGER NOT NULL,\
  tenant TEXT NOT NULL DEFAULT '',\
  op TEXT NOT NULL,\
  class TEXT NOT NULL,\
  memory_id TEXT,\
  benefit REAL NOT NULL DEFAULT 0,\
  tax REAL NOT NULL DEFAULT 0\
)";
pub const INDEX_OP_LEDGER_CLASS: &str = "\
CREATE INDEX IF NOT EXISTS idx_op_ledger_class ON op_ledger(tenant, class, at)";

// #68 B4: auto-shutdown state per op class (window-avg net below floor).
pub const SHUTDOWN_STATE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS shutdown_state (\
  class TEXT PRIMARY KEY,\
  tenant TEXT NOT NULL DEFAULT '',\
  shutdown INTEGER NOT NULL DEFAULT 0,\
  at INTEGER NOT NULL DEFAULT 0,\
  reason TEXT NOT NULL DEFAULT ''\
)";

// #88: fast-cycle immunization — producer-fed error-pattern rules consumed
// as session constraints. Local table (op_ledger precedent): rules are
// re-derivable from producer events and dedup idempotently by
// (tenant, pattern_hash), so cluster followers re-put instead of wop replay.
pub const IMMUNIZATION_RULE_DDL: &str = "\
CREATE TABLE IF NOT EXISTS immunization_rule (\
  id INTEGER PRIMARY KEY AUTOINCREMENT,\
  rule_id TEXT NOT NULL,\
  tenant TEXT NOT NULL DEFAULT '',\
  pattern_hash TEXT NOT NULL,\
  error_pattern TEXT NOT NULL,\
  correct_resolution TEXT NOT NULL,\
  source_producer TEXT NOT NULL,\
  confidence REAL NOT NULL DEFAULT 0.5,\
  hit_count INTEGER NOT NULL DEFAULT 1,\
  violation_count INTEGER NOT NULL DEFAULT 0,\
  status TEXT NOT NULL DEFAULT 'active',\
  created_at INTEGER NOT NULL,\
  updated_at INTEGER NOT NULL,\
  last_violation_at INTEGER,\
  UNIQUE(tenant, pattern_hash)\
)";
pub const INDEX_IMMUNIZATION_TENANT: &str = "\
CREATE INDEX IF NOT EXISTS idx_immunization_tenant \
ON immunization_rule(tenant, status, hit_count DESC, created_at DESC)";

pub const ALL_DDL: &[&str] = &[
    MEMORY_ITEM_DDL,
    ENTITY_DDL,
    MEMORY_ENTITY_DDL,
    RELATION_DDL,
    CONSOLIDATION_LOG_DDL,
    MERGE_LOG_DDL,
    RECONCILE_REPORT_DDL,
    WOP_LOG_DDL,
    AUDIT_LOG_DDL,
    INTERACTION_META_DDL,
    INDEX_INTERACTION,
    INDEX_SESSION,
    INDEX_TIER,
    INDEX_WOP_SEQ,
    INDEX_MEMORY_ENTITY_EID,
    INDEX_MEMORY_VECTOR_REF,
    INDEX_MEMORY_TENANT,
    INDEX_MEMORY_NAMESPACE,
    MEMORY_FTS_DDL,
    MEMORY_REVISION_DDL,
    INDEX_MEMORY_REVISION_MID,
    SHARE_GRANT_DDL,
    INDEX_SHARE_GRANT_GRANTEE,
    OP_LEDGER_DDL,
    INDEX_OP_LEDGER_CLASS,
    SHUTDOWN_STATE_DDL,
    IMMUNIZATION_RULE_DDL,
    INDEX_IMMUNIZATION_TENANT,
];

pub const ALL_PRAGMAS: &[&str] = &[PRAGMA_BUSY, PRAGMA_SYNC, PRAGMA_FK];

// §1.10: 当前 schema 版本。每次不兼容变更 (加列/改类型/删表) 递增并写 migration。
// v0: 初始 (M0-M6 累积表结构, 全 CREATE TABLE IF NOT EXISTS, 无 user_version)。
// v1: 加 idx_memory_entity_eid 索引 (§1.15 audit 反查); 旧库已由 IF NOT EXISTS 补建, 版本号记录此点。
// v2: 加 idx_memory_vector_ref 索引 (§1.3 retrieve 定向查询); 旧库由 v1→v2 迁移步补建。
// v3: #16 加 tenant 列 + idx_memory_tenant 索引 (多租户隔离); 旧库 ALTER TABLE 补列 DEFAULT '' + 补索引。
// v4: #21 加 namespace/namespace_key 列 + idx_memory_namespace 索引 (作用域命名空间);
//     旧库 ALTER TABLE 补列 DEFAULT '' + 补索引。
// v5: #39 加 memory_fts FTS5 虚表 (trigram 关键词路); 旧库迁移时回填全部明文行
//     (enc:v1: 密文行不索引 — 加密部署不走 FTS, 无明文 token 落盘)。
// v10: #57/#58 加 scope/authority/persistence/admission_json 列 + share_grant 表。
// v11: #68 B5 加 stale_sources_json 列 (级联遗忘标注); B4 加 op_ledger + shutdown_state 表
//      (net-value ledger + auto-shutdown 状态, ALL_DDL 幂等建表)。
// v12: #72 加 guideline_status/failure_mode/merge_count 列 (lesson/guideline pipeline
//      + 回归税门禁; guideline_status NULL = 非 guideline 行)。
// v13: #88 加 immunization_rule 表 (fast-cycle 免疫规则, ALL_DDL 幂等建表, 无列变更)。
// v14: #92 加 recorded_at 列 (双时态第二轴 — 系统何时学到该事实; NULL = 用 created_timestamp)。
pub const SCHEMA_VERSION: u32 = 14;

/// §1.10: 读旧库 user_version。新库/空 PRAGMA 返 0。
pub fn user_version(conn: &rusqlite::Connection) -> rusqlite::Result<u32> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok(v as u32)
}

/// §1.10: 写 user_version。
pub fn set_user_version(conn: &rusqlite::Connection, version: u32) -> rusqlite::Result<()> {
    // PRAGMA user_version 不支持绑定参数, 拼字符串 (version 为内部常量, 非用户输入, 无注入面)。
    conn.execute_batch(&format!("PRAGMA user_version = {}", version))
}

/// §1.10: 从旧版本迁移到当前 SCHEMA_VERSION。
/// 旧版无 user_version (恒 0) → 跑全量 ALL_DDL (IF NOT EXISTS 幂等) + 设版本号。
/// 后续不兼容变更在此按 from..to 分支加 ALTER/数据回填, 每段独立可回溯。
pub fn migrate(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let from = user_version(conn)?;
    if from >= SCHEMA_VERSION {
        return Ok(());
    }
    // v0 → v1: 先建主表 (空库需要), ALTER 补列后再建其余表/索引 (索引引用新列, 顺序不能反)。
    conn.execute_batch(MEMORY_ITEM_DDL)?;
    // v2 → v3: #16 加 tenant 列。ALTER TABLE ADD COLUMN 幂等性靠先查 pragma_table_info
    // (SQLite ADD COLUMN 无 IF NOT EXISTS 语法, 重复 ALTER 会报 duplicate column)。
    if from < 3 {
        let has_tenant: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='tenant'",
            [],
            |r| r.get(0),
        )?;
        if has_tenant == 0 {
            conn.execute_batch(
                "ALTER TABLE memory_item ADD COLUMN tenant TEXT NOT NULL DEFAULT ''",
            )?;
            tracing::info!("migrate: added tenant column to memory_item (v3)");
        }
        // idx_memory_tenant 已在 ALL_DDL 内 IF NOT EXISTS 补建, 此处不重复。
    }
    // v3 → v4: #21 加 namespace/namespace_key 列 (作用域命名空间)。
    if from < 4 {
        for (col, ddl) in [
            (
                "namespace",
                "ALTER TABLE memory_item ADD COLUMN namespace TEXT NOT NULL DEFAULT ''",
            ),
            (
                "namespace_key",
                "ALTER TABLE memory_item ADD COLUMN namespace_key TEXT NOT NULL DEFAULT ''",
            ),
        ] {
            let has: i64 = conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='{col}'"
                ),
                [],
                |r| r.get(0),
            )?;
            if has == 0 {
                conn.execute_batch(ddl)?;
                tracing::info!(col, "migrate: added namespace column to memory_item (v4)");
            }
        }
        // idx_memory_namespace 在下方 ALL_DDL 内 IF NOT EXISTS 补建, 此处不重复。
    }
    // 其余表 + 全部索引 (IF NOT EXISTS 幂等; namespace/tenant 列此时已就位)。
    for ddl in ALL_DDL {
        conn.execute_batch(ddl)?;
    }
    // v4 → v5: #39 FTS 回填 — 只索引明文行; 幂等靠 NOT IN (已索引的 mem_id 不重插)。
    if from < 5 {
        let n = conn.execute(
            "INSERT INTO memory_fts(mem_id, content) \
             SELECT id, content FROM memory_item \
             WHERE tombstone=0 AND content NOT LIKE 'enc:v1:%' \
             AND id NOT IN (SELECT mem_id FROM memory_fts)",
            [],
        )?;
        tracing::info!(rows = n, "migrate: backfilled memory_fts (v5)");
    }
    // v5 → v6: #44 加事实有效期窗口列 (可空, 旧行 NULL = 无窗口)。
    if from < 6 {
        for (col, ddl) in [
            (
                "valid_from",
                "ALTER TABLE memory_item ADD COLUMN valid_from INTEGER",
            ),
            (
                "valid_until",
                "ALTER TABLE memory_item ADD COLUMN valid_until INTEGER",
            ),
        ] {
            let has: i64 = conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='{col}'"
                ),
                [],
                |r| r.get(0),
            )?;
            if has == 0 {
                conn.execute_batch(ddl)?;
                tracing::info!(col, "migrate: added validity column to memory_item (v6)");
            }
        }
    }
    // v6 → v7: #45 加信任链列 — 巩固产物 confidence + 溯源 sources_json。
    if from < 7 {
        for (col, ddl) in [
            (
                "confidence",
                "ALTER TABLE memory_item ADD COLUMN confidence REAL",
            ),
            (
                "sources_json",
                "ALTER TABLE memory_item ADD COLUMN sources_json TEXT NOT NULL DEFAULT '[]'",
            ),
        ] {
            let has: i64 = conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='{col}'"
                ),
                [],
                |r| r.get(0),
            )?;
            if has == 0 {
                conn.execute_batch(ddl)?;
                tracing::info!(col, "migrate: added trust column to memory_item (v7)");
            }
        }
    }
    // v8 → v9: #49 修订历史表 — ALL_DDL 内 CREATE TABLE IF NOT EXISTS 幂等建表, 无 ALTER。
    if from < 9 {
        tracing::info!("migrate: ensured memory_revision table (v9)");
    }
    // v9 → v10: #57/#58 — safety/admission 四列 + share_grant 表 (ALL_DDL 幂等)。
    if from < 10 {
        for (col, ddl) in [
            (
                "scope",
                "ALTER TABLE memory_item ADD COLUMN scope TEXT NOT NULL DEFAULT 'session'",
            ),
            (
                "authority",
                "ALTER TABLE memory_item ADD COLUMN authority TEXT NOT NULL DEFAULT 'self'",
            ),
            (
                "persistence",
                "ALTER TABLE memory_item ADD COLUMN persistence TEXT NOT NULL DEFAULT 'normal'",
            ),
            (
                "admission_json",
                "ALTER TABLE memory_item ADD COLUMN admission_json TEXT NOT NULL DEFAULT ''",
            ),
        ] {
            let has: i64 = conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='{col}'"
                ),
                [],
                |r| r.get(0),
            )?;
            if has == 0 {
                conn.execute_batch(ddl)?;
                tracing::info!(col, "migrate: added safety column to memory_item (v10)");
            }
        }
        tracing::info!("migrate: ensured share_grant table (v10)");
    }
    // v10 → v11: #68 B5 级联遗忘标注列 + B4 ledger/shutdown 表 (ALL_DDL 幂等)。
    if from < 11 {
        let has: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='stale_sources_json'",
            [],
            |r| r.get(0),
        )?;
        if has == 0 {
            conn.execute_batch(
                "ALTER TABLE memory_item ADD COLUMN stale_sources_json TEXT NOT NULL DEFAULT '[]'",
            )?;
            tracing::info!("migrate: added stale_sources_json column to memory_item (v11)");
        }
        tracing::info!("migrate: ensured op_ledger + shutdown_state tables (v11)");
    }
    // v7 → v8: #46 per-memory ACL — owner user id 列 (可空, 旧行 NULL = 共享/旧数据)。
    if from < 8 {
        let has: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='owner'",
            [],
            |r| r.get(0),
        )?;
        if has == 0 {
            conn.execute_batch("ALTER TABLE memory_item ADD COLUMN owner TEXT")?;
            tracing::info!("migrate: added owner column to memory_item (v8)");
        }
    }
    // v11 → v12: #72 lesson/guideline pipeline — 三列 guarded ALTER
    // (guideline_status NULL = 非 guideline 行; merge_count NOT NULL DEFAULT 0)。
    if from < 12 {
        for (col, ddl) in [
            (
                "guideline_status",
                "ALTER TABLE memory_item ADD COLUMN guideline_status TEXT",
            ),
            (
                "failure_mode",
                "ALTER TABLE memory_item ADD COLUMN failure_mode TEXT",
            ),
            (
                "merge_count",
                "ALTER TABLE memory_item ADD COLUMN merge_count INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            let has: i64 = conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='{col}'"
                ),
                [],
                |r| r.get(0),
            )?;
            if has == 0 {
                conn.execute_batch(ddl)?;
                tracing::info!(col, "migrate: added guideline column to memory_item (v12)");
            }
        }
    }
    // v13 → v14: #92 bi-temporal edges — recorded_at 可空列 (NULL = 用 created_timestamp)。
    if from < 14 {
        let has: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='recorded_at'",
            [],
            |r| r.get(0),
        )?;
        if has == 0 {
            conn.execute_batch("ALTER TABLE memory_item ADD COLUMN recorded_at INTEGER")?;
            tracing::info!("migrate: added recorded_at column to memory_item (v14)");
        }
    }
    set_user_version(conn, SCHEMA_VERSION)?;
    tracing::info!(from = from, to = SCHEMA_VERSION, "schema migrated");
    Ok(())
}
