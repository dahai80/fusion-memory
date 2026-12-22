//! SQLite 持久化。WAL 模式 + MemoryItem 全字段 CRUD。PRD §4.3, §8.4。

use std::path::Path;
use std::time::Duration;

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::error::{PersistError, PersistResult};
use crate::schema;
use fm_core::{
    ConsolidationReport, EntityNode, MemoryItem, MemoryRevision, MemoryTier, MemoryType,
    NamespaceFilter, OpCostRecord,
};

// P4: 递归 CTE 结果集扇出上限 (graph_affinity 远端节点贡献 0.5^h 指数衰减, 截断无损精度)。
const N_HOP_RESULT_LIMIT: i64 = 256;

// §1.1: r2d2 连接池 (打破单 Mutex<Connection> 串行)。PooledConnection DerefMut → Connection,
// 调用点 (prepare_cached / transaction) 零改动。WAL 原生 1 写 N 读, 池大小 8 够并发读。
const POOL_SIZE: u32 = 8;
// P1-9: pool get 超时 (r2d2 connection_timeout, get() 默认用它)。池满时 get() 等空连最多 5s,
// 超时返 GetTimeout (Display 含 "timed out") → 映射 MemoryError::Busy (可重试), 非无限阻塞。
// r2d2 默认 30s; 显式 5s 兜底防死锁/慢查询拖垮整体。connection_timeout 须 >0 (r2d2 会 panic)。
const POOL_GET_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Persist {
    pool: Pool<SqliteConnectionManager>,
    // v1.0.0 B-1: 静态加密。None = 明文模式 (兼容旧行为)。
    cipher: Option<crate::crypto::Cipher>,
}

impl Persist {
    pub fn open(path: impl AsRef<Path>) -> PersistResult<Self> {
        let mgr = SqliteConnectionManager::file(path).with_init(|conn| {
            Self::init_conn(conn).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        });
        let pool = Pool::builder()
            .max_size(POOL_SIZE)
            .connection_timeout(POOL_GET_TIMEOUT)
            .build(mgr)?;
        let cipher = crate::crypto::Cipher::from_env()?;
        info!(
            "persist opened (WAL, pool size {POOL_SIZE}, get_timeout 5s, encrypt={})",
            cipher.is_some()
        );
        Ok(Self { pool, cipher })
    }

    pub fn open_in_memory() -> PersistResult<Self> {
        // in-memory 池: 共享空 DB URL (r2d2 每连独立 open_in_memory → 各自私有 DB)。
        // 单测用, 跨连隔离不影响 (测试均单线程串行)。WAL pragma 在 in-memory 无效但不报错。
        let mgr = SqliteConnectionManager::memory().with_init(|conn| {
            Self::init_conn(conn).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        });
        let pool = Pool::builder()
            .max_size(POOL_SIZE)
            .connection_timeout(POOL_GET_TIMEOUT)
            .build(mgr)?;
        debug!("persist opened (in-memory, pool size {POOL_SIZE}, get_timeout 5s)");
        Ok(Self { pool, cipher: None })
    }

    /// v1.0.0 B-1: 显式注入 cipher (测试用, 覆盖 env)。返 Self 供链式。
    pub fn with_cipher(mut self, cipher: Option<crate::crypto::Cipher>) -> Self {
        self.cipher = cipher;
        self
    }

    fn init_conn(conn: &mut rusqlite::Connection) -> PersistResult<()> {
        conn.execute_batch(schema::PRAGMA_WAL)?;
        for p in schema::ALL_PRAGMAS {
            conn.execute_batch(p)?;
        }
        // §1.10: 旧版直接遍历 ALL_DDL, 无 user_version → 升级时无法区分"已建"与"需迁移",
        // 不兼容变更只能赌 IF NOT EXISTS (加列场景失效)。改: schema::migrate 按 user_version 跑增量迁移。
        schema::migrate(conn)?;
        Ok(())
    }

    // §1.1: 从池租连接 (PooledConnection DerefMut → Connection)。池满时等空连而非串行全部访问。
    // Poisoned 语义失效 (r2d2 池无 poison, 连接 panic 自动回收), 保留错误枚举兼容上层 match。
    fn conn(&self) -> PersistResult<r2d2::PooledConnection<SqliteConnectionManager>> {
        self.pool
            .get()
            .map_err(|e| PersistError::Pool(e.to_string()))
    }

    // §1.1: 事务路径用同一池 (WAL 写串行在 DB 层保证, 不需独立写连接)。DerefMut 支持 transaction()。
    fn conn_mut(&self) -> PersistResult<r2d2::PooledConnection<SqliteConnectionManager>> {
        self.pool
            .get()
            .map_err(|e| PersistError::Pool(e.to_string()))
    }

    /// P0-4: 备份 SQLite 到目标文件。用 VACUUM INTO 生成一致快照 (WAL 合并进单文件, 无需停写)。
    /// 目标文件不应已存在 (SQLite VACUUM INTO 要求目标不存在)。返回写入字节数。
    pub fn backup_sqlite(&self, dest: impl AsRef<Path>) -> PersistResult<u64> {
        let dest = dest.as_ref();
        if dest.exists() {
            return Err(PersistError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "backup target already exists: {} (refusing overwrite)",
                    dest.display()
                ),
            )));
        }
        let conn = self.conn()?;
        // VACUUM INTO 在线一致快照: 不阻塞写, 产出独立可移植 .db 文件 (含全部 schema+数据)。
        let dest_str = dest.to_str().ok_or_else(|| {
            PersistError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "backup path not utf-8",
            ))
        })?;
        conn.execute_batch(&format!("VACUUM INTO '{}'", dest_str.replace('\'', "''")))?;
        let bytes = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        info!(dest = %dest.display(), bytes, "sqlite backup done (VACUUM INTO)");
        Ok(bytes)
    }

    /// M8 #49: 内容变化时把旧内容快照进 memory_revision (audit_log 之外的版本层)。
    /// 快照用解密后的明文? 不 — 直接存旧 enc 列值 (同加密语义, 明文不额外落盘)。
    /// 仅当旧行存在且内容不同才记 (INSERT OR REPLACE 幂等重放不产生重复修订)。
    fn maybe_record_revision(
        tx: &rusqlite::Transaction,
        memory_id: &str,
        new_enc_content: &str,
        reason: &str,
        at: u64,
    ) -> PersistResult<()> {
        let old: Option<String> = tx
            .query_row(
                "SELECT content FROM memory_item WHERE id=?1",
                params![memory_id],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        if let Some(old_enc) = old {
            if old_enc != new_enc_content {
                tx.execute(
                    "INSERT INTO memory_revision(memory_id,content,reason,at) VALUES(?1,?2,?3,?4)",
                    params![memory_id, old_enc, reason, at as i64],
                )?;
            }
        }
        Ok(())
    }

    pub fn put_memory(&self, item: &MemoryItem) -> PersistResult<()> {
        // H1: memory_item + entity + memory_entity 三类 INSERT 包进单 transaction,
        // 中途任一失败 → rollback, 不留半截实体行 (无事务时 insert 成功后 entity 循环失败留孤儿)。
        let mut conn = self.conn_mut()?;
        let tx = conn.transaction()?;
        let entities_json = serde_json::to_string(&item.entities)?;
        let enc_content = crate::crypto::encrypt_field(self.cipher.as_ref(), &item.content)?;
        let enc_entities = crate::crypto::encrypt_field(self.cipher.as_ref(), &entities_json)?;
        Self::maybe_record_revision(
            &tx,
            &item.id,
            &enc_content,
            "put",
            item.last_accessed_timestamp,
        )?;
        tx.execute(
            schema::MEMORY_ITEM_DDL_INSERT,
            params![
                item.id,
                item.interaction_id,
                item.turn_idx as i64,
                item.session_id,
                item.tenant,
                item.memory_type.as_str(),
                item.tier.as_str(),
                enc_content,
                item.vector_ref,
                item.weight,
                item.access_count as i64,
                item.last_accessed_timestamp as i64,
                item.created_timestamp as i64,
                item.provenance,
                item.tombstone as i64,
                item.entities_pending as i64,
                enc_entities,
                item.namespace,
                item.namespace_key,
                item.valid_from.map(|v| v as i64),
                item.valid_until.map(|v| v as i64),
                item.confidence.map(|c| c as f64),
                serde_json::to_string(&item.sources).expect("sources_json serialize"),
                item.owner,
                item.scope.as_str(),
                item.authority.as_str(),
                item.persistence.as_str(),
                item.admission
                    .as_ref()
                    .map(|a| serde_json::to_string(a).expect("admission_json serialize"))
                    .unwrap_or_default(),
                serde_json::to_string(&item.stale_sources).expect("stale_sources_json serialize"),
                item.guideline_status,
                item.failure_mode,
                item.merge_count as i64,
                item.recorded_at.map(|v| v as i64),
            ],
        )?;
        for e in &item.entities {
            tx.execute(
                "INSERT OR IGNORE INTO entity(id,name,aliases,entity_type) VALUES(?1,?2,?3,?4)",
                params![
                    e.id,
                    e.name,
                    serde_json::to_string(&e.aliases)?,
                    e.entity_type.as_str()
                ],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO memory_entity(memory_id,entity_id) VALUES(?1,?2)",
                params![item.id, e.id],
            )?;
        }
        // #39: FTS5 keyword index sync (plaintext mode only — cipher mode leaves no
        // plaintext tokens on disk, B-1 field encryption stays airtight).
        // DELETE-then-INSERT keeps the index correct on re-put (merge overwrite).
        if self.cipher.is_none() {
            tx.execute("DELETE FROM memory_fts WHERE mem_id=?1", params![item.id])?;
            if !item.tombstone {
                tx.execute(
                    "INSERT INTO memory_fts(mem_id, content) VALUES(?1,?2)",
                    params![item.id, item.content],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// §2.4: put_memory + append_wop 单 transaction 原子落库。
    /// 旧版两步独立 INSERT (put_memory commit 后 append_wop 单独 execute),
    /// 崩溃窗口小但分叉永久静默: memory_item 行在但 wop_log 无 → follower since_seq 永拉不到。
    /// 改: 同一 conn.transaction 包 memory_item+entity+memory_entity+wop_log, 中途任一失败全 rollback。
    /// 返 wop seq (last_insert_rowid)。wop payload 不含向量 (follower 本地 re-embed, §6.3)。
    pub fn put_memory_with_wop(
        &self,
        item: &MemoryItem,
        wop_op: &str,
        wop_payload: &str,
        at: u64,
    ) -> PersistResult<i64> {
        let mut conn = self.conn_mut()?;
        let tx = conn.transaction()?;
        let entities_json = serde_json::to_string(&item.entities)?;
        let enc_content = crate::crypto::encrypt_field(self.cipher.as_ref(), &item.content)?;
        let enc_entities = crate::crypto::encrypt_field(self.cipher.as_ref(), &entities_json)?;
        Self::maybe_record_revision(
            &tx,
            &item.id,
            &enc_content,
            "put",
            item.last_accessed_timestamp,
        )?;
        tx.execute(
            schema::MEMORY_ITEM_DDL_INSERT,
            params![
                item.id,
                item.interaction_id,
                item.turn_idx as i64,
                item.session_id,
                item.tenant,
                item.memory_type.as_str(),
                item.tier.as_str(),
                enc_content,
                item.vector_ref,
                item.weight,
                item.access_count as i64,
                item.last_accessed_timestamp as i64,
                item.created_timestamp as i64,
                item.provenance,
                item.tombstone as i64,
                item.entities_pending as i64,
                enc_entities,
                item.namespace,
                item.namespace_key,
                item.valid_from.map(|v| v as i64),
                item.valid_until.map(|v| v as i64),
                item.confidence.map(|c| c as f64),
                serde_json::to_string(&item.sources).expect("sources_json serialize"),
                item.owner,
                item.scope.as_str(),
                item.authority.as_str(),
                item.persistence.as_str(),
                item.admission
                    .as_ref()
                    .map(|a| serde_json::to_string(a).expect("admission_json serialize"))
                    .unwrap_or_default(),
                serde_json::to_string(&item.stale_sources).expect("stale_sources_json serialize"),
                item.guideline_status,
                item.failure_mode,
                item.merge_count as i64,
                item.recorded_at.map(|v| v as i64),
            ],
        )?;
        for e in &item.entities {
            tx.execute(
                "INSERT OR IGNORE INTO entity(id,name,aliases,entity_type) VALUES(?1,?2,?3,?4)",
                params![
                    e.id,
                    e.name,
                    serde_json::to_string(&e.aliases)?,
                    e.entity_type.as_str()
                ],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO memory_entity(memory_id,entity_id) VALUES(?1,?2)",
                params![item.id, e.id],
            )?;
        }
        // #39: FTS5 keyword index sync (same plaintext-only rule as put_memory).
        if self.cipher.is_none() {
            tx.execute("DELETE FROM memory_fts WHERE mem_id=?1", params![item.id])?;
            if !item.tombstone {
                tx.execute(
                    "INSERT INTO memory_fts(mem_id, content) VALUES(?1,?2)",
                    params![item.id, item.content],
                )?;
            }
        }
        tx.execute(
            "INSERT INTO wop_log(op,payload,at) VALUES(?1,?2,?3)",
            params![wop_op, wop_payload, at as i64],
        )?;
        let seq = tx.last_insert_rowid();
        tx.commit()?;
        debug!(seq, op = wop_op, "put_memory_with_wop atomic");
        Ok(seq)
    }

    /// M8 #49: 内容修订历史 (旧内容快照, 新→旧)。content 按当前 cipher 解密 —
    /// 修订行存的是写入当时的 enc 值, cipher 轮换后旧 rev 可能解不开 (fail-visible 落原文)。
    pub fn list_revisions(
        &self,
        memory_id: &str,
        limit: u64,
    ) -> PersistResult<Vec<MemoryRevision>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT rev, memory_id, content, reason, at FROM memory_revision              WHERE memory_id=?1 ORDER BY rev DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![memory_id, limit as i64], |r| {
            Ok(MemoryRevision {
                rev: r.get::<_, i64>(0)?.max(0) as u64,
                memory_id: r.get(1)?,
                content: r.get(2)?,
                reason: r.get(3)?,
                at: r.get::<_, i64>(4)?.max(0) as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            let mut m = r?;
            m.content = self
                .cipher
                .as_ref()
                .map_or_else(|| m.content.clone(), |c| c.decrypt(&m.content));
            out.push(m);
        }
        Ok(out)
    }

    pub fn get_memory(&self, id: &str) -> PersistResult<Option<MemoryItem>> {
        let conn = self.conn()?;
        // §3.12: 旧版每次 prepare(SELECT * WHERE id=?) → 每请求重新解析 SQL + 建预处理句柄。
        // 改: prepare_cached 复用 Connection 缓存的预处理句柄 (单 conn 被 Mutex 持久化, 缓存跨调用有效)。
        let mut stmt = conn.prepare_cached(schema::MEMORY_ITEM_DDL_SELECT_BY_ID)?;
        let row = stmt
            .query_row(params![id], |r| row_to_memory(r, self.cipher.as_ref()))
            .optional()?;
        Ok(row)
    }

    // HARN-001: interaction-level metadata persistence. One row per interaction,
    // encrypted at rest (same cipher discipline as memory content/entities).
    pub fn put_interaction_meta(
        &self,
        interaction_id: &str,
        tenant: &str,
        metadata_json: &str,
    ) -> PersistResult<()> {
        let enc = crate::crypto::encrypt_field(self.cipher.as_ref(), metadata_json)?;
        let conn = self.conn_mut()?;
        conn.execute(
            "INSERT OR REPLACE INTO interaction_meta (interaction_id, tenant, metadata) VALUES (?1, ?2, ?3)",
            params![interaction_id, tenant, enc],
        )?;
        Ok(())
    }

    pub fn get_interaction_meta(&self, interaction_id: &str) -> PersistResult<Option<String>> {
        let conn = self.conn()?;
        let row: Option<String> = conn
            .query_row(
                "SELECT metadata FROM interaction_meta WHERE interaction_id=?1",
                params![interaction_id],
                |r| r.get(0),
            )
            .optional()?;
        match row {
            Some(enc) => Ok(Some(crate::crypto::decrypt_field(
                self.cipher.as_ref(),
                &enc,
            ))),
            None => Ok(None),
        }
    }

    pub fn list_by_interaction(&self, interaction_id: &str) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM memory_item WHERE interaction_id=?1 AND tombstone=0 ORDER BY turn_idx ASC",
        )?;
        let rows = stmt.query_map(params![interaction_id], |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_all(&self) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM memory_item WHERE tombstone=0 ORDER BY created_timestamp ASC",
        )?;
        let rows = stmt.query_map([], |r| row_to_memory(r, self.cipher.as_ref()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #16: 按 tenant 列全量活记忆 (consolidate 多租户作用域扫描)。
    /// tenant="" 即默认租户, 语义与 list_all() 等价 (旧库迁移后 tenant 列全 '')。
    pub fn list_all_by_tenant(&self, tenant: &str) -> PersistResult<Vec<MemoryItem>> {
        self.list_all_by_tenant_scoped(tenant, &NamespaceFilter::default())
    }

    /// issue #21: 按 tenant + namespace 可见域列全部活跃记忆 (project 叠 user)。
    /// namespace 空 = 旧行为 (该租户全量)。
    pub fn list_all_by_tenant_scoped(
        &self,
        tenant: &str,
        ns: &NamespaceFilter,
    ) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let (pred, ns_params) = ns_predicate(ns, 2)?;
        let sql = format!(
            "SELECT * FROM memory_item WHERE tombstone=0 AND tenant=?1{pred} ORDER BY created_timestamp ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(tenant.to_string())];
        bound.extend(
            ns_params
                .into_iter()
                .map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
        );
        let refs: Vec<&dyn rusqlite::ToSql> = bound.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |r| row_to_memory(r, self.cipher.as_ref()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #64 T2: distinct namespace_key 值 per tenant + tier (agent-studio T3 枚举 team 锚点用)。
    /// 返回 key 列表, 不泄露内容。tier 必须非空且合法 (fail-closed)。tombstoned 排除。
    pub fn list_namespace_keys(&self, tenant: &str, tier: &str) -> PersistResult<Vec<String>> {
        use fm_core::namespace::is_valid_namespace;
        if tier.is_empty() || !is_valid_namespace(tier) {
            return Err(PersistError::Namespace(tier.to_string()));
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT namespace_key FROM memory_item \
             WHERE tombstone=0 AND tenant=?1 AND namespace=?2 AND namespace_key != '' \
             ORDER BY namespace_key ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![tenant, tier], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// §1.3: 按 vector_ref 集合定向查 memory_item。替代 retrieve_context 旧版 list_all 全表扫 +
    /// HashMap (10k 记忆 ≈ 2MB clone/次, 仅为查 ~10 个 KNN 命中)。走 idx_memory_vector_ref 索引,
    /// vector_ref 作 TEXT 存 (u64 的字符串形), IN(...) 谓词对 TEXT 索引同样命中。空集返空。
    pub fn get_by_vector_refs(&self, vec_refs: &[u64]) -> PersistResult<Vec<MemoryItem>> {
        if vec_refs.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        // vector_ref 存 TEXT; 绑定 u64 → rusqlite ToSql 转 TEXT 比较一致 (插入也是 u64.to_string())。
        let refs_str: Vec<String> = vec_refs.iter().map(|v| v.to_string()).collect();
        let placeholders = (0..refs_str.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT * FROM memory_item WHERE tombstone=0 AND vector_ref IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(refs_str.iter()), |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #16: 按 tenant 作用域的 vector_ref 定向查 (retrieve_context KNN 命中后回填记忆,
    /// 防跨租户泄露: tenant-A 的 KNN 命中 vector_ref 不能取到 tenant-B 同 vec_ref 的记忆行)。
    /// tenant="" 即默认租户。空 vec_refs 返空。
    pub fn get_by_vector_refs_tenant(
        &self,
        vec_refs: &[u64],
        tenant: &str,
    ) -> PersistResult<Vec<MemoryItem>> {
        self.get_by_vector_refs_tenant_scoped(vec_refs, tenant, &NamespaceFilter::default())
    }

    /// issue #21: tenant + namespace 可见域定向查 (retrieve_context KNN 命中回填)。
    pub fn get_by_vector_refs_tenant_scoped(
        &self,
        vec_refs: &[u64],
        tenant: &str,
        ns: &NamespaceFilter,
    ) -> PersistResult<Vec<MemoryItem>> {
        if vec_refs.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let refs_str: Vec<String> = vec_refs.iter().map(|v| v.to_string()).collect();
        // 占位: ?1..?n 为 vec_refs, ?(n+1) 为 tenant, 其后为 namespace 过滤键。
        let placeholders = (0..refs_str.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(",");
        let tenant_pos = refs_str.len() + 1;
        let (pred, ns_params) = ns_predicate(ns, tenant_pos + 1)?;
        let sql = format!(
            "SELECT * FROM memory_item WHERE tombstone=0 AND tenant=?{tenant_pos}{pred} AND vector_ref IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = refs_str
            .iter()
            .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>)
            .collect();
        params_vec.push(Box::new(tenant.to_string()));
        params_vec.extend(
            ns_params
                .into_iter()
                .map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
        );
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params_refs.as_slice(), |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// M1 #39: FTS5 keyword search (BM25). Returns (mem_id, bm25_rank) pairs ordered
    /// best-first (rank ASC — bm25() returns negative values, more negative = better).
    /// Cipher mode returns empty (no plaintext token index on disk, B-1).
    /// Terms shorter than 3 chars are dropped (trigram tokenizer minimum).
    pub fn fts_search(
        &self,
        query: &str,
        limit: usize,
        tenant: &str,
        ns: &NamespaceFilter,
    ) -> PersistResult<Vec<(String, f64)>> {
        if self.cipher.is_some() {
            tracing::debug!("fts_search skipped: field cipher active (B-1, no plaintext index)");
            return Ok(Vec::new());
        }
        let terms = fts_terms(query);
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let match_q = terms.join(" OR ");
        // placeholder layout: ?1 match, ?2 tenant, ns keys from ?3, LIMIT last
        let ns_start = 3usize;
        let (pred, ns_params) = ns_predicate(ns, ns_start)?;
        let limit_pos = ns_start + ns_params.len();
        let sql = format!(
            "SELECT f.mem_id, bm25(memory_fts) \
             FROM memory_fts f JOIN memory_item m ON m.id=f.mem_id \
             WHERE memory_fts MATCH ?1 AND m.tombstone=0 AND m.tenant=?2{pred} \
             ORDER BY 2 ASC LIMIT ?{limit_pos}"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(match_q.clone()), Box::new(tenant.to_string())];
        params_vec.extend(
            ns_params
                .into_iter()
                .map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
        );
        params_vec.push(Box::new(limit as i64));
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params_refs.as_slice(), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        tracing::debug!(hits = out.len(), terms = %match_q, "fts_search done");
        Ok(out)
    }

    /// M1 #39: tenant + namespace scoped load by primary id set (FTS hit backfill).
    pub fn get_by_ids_tenant_scoped(
        &self,
        ids: &[String],
        tenant: &str,
        ns: &NamespaceFilter,
    ) -> PersistResult<Vec<MemoryItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let placeholders = (0..ids.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(",");
        let tenant_pos = ids.len() + 1;
        let (pred, ns_params) = ns_predicate(ns, tenant_pos + 1)?;
        let sql = format!(
            "SELECT * FROM memory_item WHERE tombstone=0 AND tenant=?{tenant_pos}{pred} AND id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = ids
            .iter()
            .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>)
            .collect();
        params_vec.push(Box::new(tenant.to_string()));
        params_vec.extend(
            ns_params
                .into_iter()
                .map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
        );
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params_refs.as_slice(), |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn count(&self) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memory_item WHERE tombstone=0",
            [],
            |row| row.get(0),
        )?;
        Ok(n as u64)
    }

    /// #16: 按 tenant 计数 (count RPC 多租户作用域)。
    pub fn count_by_tenant(&self, tenant: &str) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memory_item WHERE tombstone=0 AND tenant=?1",
            params![tenant],
            |row| row.get(0),
        )?;
        Ok(n as u64)
    }

    /// §1.15: 按实体 id 反查记忆 (替代 audit_memory_access 的 list_all 全表扫)。
    /// 旧版 list_all() 拉全表 + Rust filter → O(N) 内存扫, N 大时 audit 拖垮服务。
    /// 改: memory_entity join 走 (memory_id, entity_id) PK 索引, 按 entity_id 子集查, 只返回命中行。
    /// 用 `?` 占位 + rusqlite params![rusqlite::params_from_iter] 绑定变长 entity_ids。
    pub fn audit_by_entities(&self, entity_ids: &[String]) -> PersistResult<Vec<MemoryItem>> {
        if entity_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        // rarray 需扩展; 用手动 IN(?1,?2,...) 占位规避 carray/rarray 依赖, 与现有 params! 风格一致。
        let placeholders: Vec<String> = (0..entity_ids.len())
            .map(|i| format!("?{}", i + 1))
            .collect();
        let sql = format!(
            "SELECT m.* FROM memory_item m \
             JOIN memory_entity me ON me.memory_id = m.id \
             WHERE me.entity_id IN ({}) AND m.tombstone = 0 \
             ORDER BY m.created_timestamp ASC",
            placeholders.join(", ")
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = entity_ids
            .iter()
            .map(|s| s as &dyn rusqlite::ToSql)
            .collect();
        let rows = stmt.query_map(params.as_slice(), |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn tombstone_memory(&self, id: &str) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE memory_item SET tombstone=1 WHERE id=?1",
            params![id],
        )?;
        Ok(())
    }

    /// 反 tombstone: 恢复 source 记忆可见性 (P1-2 half-merge 补偿 + unmerge 路径共用)。
    /// 与 tombstone_memory 对称, 仅置 tombstone=0, 不重建向量 (向量由调用方按需 insert_vector)。
    pub fn untombstone_memory(&self, id: &str) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE memory_item SET tombstone=0 WHERE id=?1",
            params![id],
        )?;
        Ok(())
    }

    // #68 B5: cascade forgetting — dependent discovery for stale-source annotation.

    /// #68 B5: ids of live (non-tombstoned) memories that depend on `id` — either
    /// citing it in `sources_json` or having absorbed it via a merge (merge_log
    /// target rows). LIKE is only a cheap prefilter; exact membership is verified
    /// by JSON parse, so false-positive LIKE hits are dropped.
    pub fn dependents_of(&self, id: &str, tenant: &str) -> PersistResult<Vec<String>> {
        let conn = self.conn()?;
        let mut out: Vec<String> = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT id, sources_json FROM memory_item \
             WHERE tombstone=0 AND id != ?1 AND tenant=?2 AND sources_json LIKE ?3",
        )?;
        let rows = stmt.query_map(params![id, tenant, format!("%{id}%")], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for r in rows {
            let (mid, sources_json) = r?;
            let sources: Vec<String> = serde_json::from_str(&sources_json).unwrap_or_default();
            if sources.iter().any(|s| s == id) {
                out.push(mid);
            }
        }
        // Merge absorption: targets that absorbed this source are dependents too
        // (their merged content references the forgotten source).
        let mut stmt2 = conn.prepare(
            "SELECT DISTINCT m.target_id FROM merge_log m \
             JOIN memory_item t ON t.id = m.target_id AND t.tombstone=0 AND t.tenant=?2 \
             WHERE m.source_id = ?1 AND m.target_id != ?1",
        )?;
        let rows2 = stmt2.query_map(params![id, tenant], |r| r.get::<_, String>(0))?;
        for r in rows2 {
            out.push(r?);
        }
        Ok(out)
    }

    // #68 B4: net-value ledger (policy lives in engine; persist does raw rows).

    /// #68 B4: record one caller-supplied op cost row.
    pub fn ledger_insert(&self, rec: &OpCostRecord, tenant: &str, at: u64) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO op_ledger(at,tenant,op,class,memory_id,benefit,tax) \
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                at as i64,
                tenant,
                rec.op,
                rec.class,
                rec.memory_id,
                rec.benefit,
                rec.tax
            ],
        )?;
        Ok(())
    }

    /// #68 B4: per-class windowed aggregation since `since` (inclusive).
    /// Returns (class, ops, benefit_sum, tax_sum) ordered by class.
    pub fn ledger_class_sums(
        &self,
        tenant: &str,
        since: u64,
    ) -> PersistResult<Vec<(String, u64, f64, f64)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT class, COUNT(*), SUM(benefit), SUM(tax) FROM op_ledger \
             WHERE tenant=?1 AND at>=?2 GROUP BY class ORDER BY class",
        )?;
        let rows = stmt.query_map(params![tenant, since as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #68 B4: all shutdown-state rows for one tenant: (class, shutdown, at, reason).
    pub fn shutdown_all(&self, tenant: &str) -> PersistResult<Vec<(String, bool, u64, String)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT class, shutdown, at, reason FROM shutdown_state \
             WHERE tenant=?1 ORDER BY class",
        )?;
        let rows = stmt.query_map(params![tenant], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, i64>(2)? as u64,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #68 B4: shutdown state for one class. None = never evaluated.
    pub fn shutdown_get(
        &self,
        tenant: &str,
        class: &str,
    ) -> PersistResult<Option<(bool, u64, String)>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                "SELECT shutdown, at, reason FROM shutdown_state WHERE tenant=?1 AND class=?2",
                params![tenant, class],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? != 0,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(row)
    }

    /// #68 B4: write shutdown state for one class (upsert; reenable sets shutdown=false).
    pub fn shutdown_set(
        &self,
        tenant: &str,
        class: &str,
        shutdown: bool,
        at: u64,
        reason: &str,
    ) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO shutdown_state(class,tenant,shutdown,at,reason) \
             VALUES(?1,?2,?3,?4,?5)",
            params![class, tenant, shutdown as i64, at as i64, reason],
        )?;
        Ok(())
    }

    /// P1-2 测试钩子: DROP merge_log 表使后续 record_merge 报错, 注入 half-merge 场景。
    /// 仅 feature="test-utils", 生产永不启用。
    #[cfg(feature = "test-utils")]
    pub fn break_merge_log_for_test(&self) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute("DROP TABLE IF EXISTS merge_log", [])?;
        Ok(())
    }

    /// #72: 按 failure_mode 取活跃 lesson 行 (guideline_status IS NULL 且 provenance='lesson',
    /// tenant 作用域, tombstone 排除, 创建时间升序 = 最早失败先吸收)。
    pub fn lessons_by_mode(&self, mode: &str, tenant: &str) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM memory_item WHERE failure_mode=?1 AND tenant=?2 AND tombstone=0 \
             AND guideline_status IS NULL AND provenance='lesson' ORDER BY created_timestamp ASC",
        )?;
        let rows = stmt.query_map(params![mode, tenant], |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #72: 取某 failure_mode 当前 guideline (同 mode 至多一条活跃 guideline)。
    pub fn guideline_by_mode(&self, mode: &str, tenant: &str) -> PersistResult<Option<MemoryItem>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT * FROM memory_item WHERE failure_mode=?1 AND tenant=?2 AND tombstone=0 \
             AND guideline_status IS NOT NULL LIMIT 1",
            params![mode, tenant],
            |r| row_to_memory(r, self.cipher.as_ref()),
        )
        .optional()
        .map_err(Into::into)
    }

    /// #72: 列 guideline 行, 可选 status 过滤 (注入面默认只取 'live')。
    /// 租户作用域, tombstone 排除, merge_count 降序 (吸收越多越靠前)。
    pub fn list_guidelines(
        &self,
        status: Option<&str>,
        tenant: &str,
        limit: u32,
    ) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let sql = match status {
            Some(_) => {
                "SELECT * FROM memory_item WHERE guideline_status=?1 AND tenant=?2 AND tombstone=0 \
                 ORDER BY merge_count DESC, created_timestamp DESC LIMIT ?3"
            }
            None => {
                "SELECT * FROM memory_item WHERE guideline_status IS NOT NULL AND tenant=?2 \
                 AND tombstone=0 ORDER BY merge_count DESC, created_timestamp DESC LIMIT ?3"
            }
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![status, tenant, limit as i64], |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // #88 fast-cycle immunization — producer-fed error-pattern rules in a
    // dedicated local table (op_ledger precedent: re-derivable state, dedup
    // idempotent, followers re-put instead of wop replay).

    fn row_to_immunization(r: &rusqlite::Row) -> rusqlite::Result<fm_core::ImmunizationRule> {
        Ok(fm_core::ImmunizationRule {
            id: r.get("rule_id")?,
            pattern_hash: r.get("pattern_hash")?,
            error_pattern: r.get("error_pattern")?,
            correct_resolution: r.get("correct_resolution")?,
            source_producer: r.get("source_producer")?,
            confidence: r.get("confidence")?,
            hit_count: r.get::<_, i64>("hit_count")? as u64,
            violation_count: r.get::<_, i64>("violation_count")? as u64,
            status: r.get("status")?,
            created_at: r.get::<_, i64>("created_at")? as u64,
        })
    }

    /// Upsert one rule, dedup by (tenant, pattern_hash). Existing row:
    /// hit_count increments, resolution/producer/confidence refresh, a
    /// demoted row revives on fresh evidence (created_at preserved).
    pub fn immunization_upsert(
        &self,
        rule: &fm_core::ImmunizationRule,
        tenant: &str,
        now: u64,
    ) -> PersistResult<(fm_core::ImmunizationRule, bool)> {
        let rule_id = rule.id.as_str();
        let pattern_hash = rule.pattern_hash.as_str();
        let error_pattern = rule.error_pattern.as_str();
        let correct_resolution = rule.correct_resolution.as_str();
        let source_producer = rule.source_producer.as_str();
        let confidence = rule.confidence;
        let conn = self.conn()?;
        let existing: i64 = conn.query_row(
            "SELECT COUNT(*) FROM immunization_rule WHERE tenant=?1 AND pattern_hash=?2",
            params![tenant, pattern_hash],
            |r| r.get(0),
        )?;
        let created = existing == 0;
        if created {
            conn.execute(
                "INSERT INTO immunization_rule \
                 (rule_id, tenant, pattern_hash, error_pattern, correct_resolution, \
                  source_producer, confidence, hit_count, violation_count, status, \
                  created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 0, 'active', ?8, ?8)",
                params![
                    rule_id,
                    tenant,
                    pattern_hash,
                    error_pattern,
                    correct_resolution,
                    source_producer,
                    confidence,
                    now as i64
                ],
            )?;
        } else {
            // Dedup: hit_count increments, resolution/producer/confidence
            // refresh, a demoted row revives on fresh evidence (created_at
            // and violation history preserved).
            conn.execute(
                "UPDATE immunization_rule SET rule_id=?1, error_pattern=?4, \
                 correct_resolution=?5, source_producer=?6, confidence=?7, \
                 hit_count=hit_count+1, status='active', updated_at=?8 \
                 WHERE tenant=?2 AND pattern_hash=?3",
                params![
                    rule_id,
                    tenant,
                    pattern_hash,
                    error_pattern,
                    correct_resolution,
                    source_producer,
                    confidence,
                    now as i64
                ],
            )?;
        }
        let item = conn.query_row(
            "SELECT * FROM immunization_rule WHERE tenant=?1 AND pattern_hash=?2",
            params![tenant, pattern_hash],
            Self::row_to_immunization,
        )?;
        Ok((item, created))
    }

    /// Lazy demotion: TTL expiry + repeated non-validation (violation
    /// threshold), policy-owned by the engine. Returns demoted row count.
    pub fn immunization_demote_expired(
        &self,
        tenant: &str,
        now: u64,
        ttl_ms: u64,
        max_violations: u64,
    ) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n = conn.execute(
            "UPDATE immunization_rule SET status='demoted', updated_at=?1 \
             WHERE tenant=?2 AND status='active' AND \
             (created_at + ?3 < ?1 OR violation_count >= ?4)",
            params![now as i64, tenant, ttl_ms as i64, max_violations as i64],
        )?;
        Ok(n as u64)
    }

    /// Query active rules (optionally demoted too), ranked hit_count DESC
    /// then recency DESC, bounded. `pattern_hash` exact match first when
    /// given; `tokens` (already split by the engine) OR-match on the pattern.
    pub fn immunization_list(
        &self,
        tenant: &str,
        pattern_hash: Option<&str>,
        tokens: &[String],
        include_demoted: bool,
        limit: u32,
    ) -> PersistResult<Vec<fm_core::ImmunizationRule>> {
        let conn = self.conn()?;
        let mut sql = String::from("SELECT * FROM immunization_rule WHERE tenant=?1");
        let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> =
            vec![Box::new(tenant.to_string())];
        if !include_demoted {
            sql.push_str(" AND status='active'");
        }
        if pattern_hash.is_some() || !tokens.is_empty() {
            sql.push_str(" AND (");
            let mut clauses: Vec<String> = Vec::new();
            if let Some(h) = pattern_hash {
                clauses.push(format!("pattern_hash=?{}", params_vec.len() + 1));
                params_vec.push(Box::new(h.to_string()));
            }
            for t in tokens {
                clauses.push(format!("error_pattern LIKE ?{}", params_vec.len() + 1));
                params_vec.push(Box::new(format!("%{t}%")));
            }
            sql.push_str(&clauses.join(" OR "));
            sql.push(')');
        }
        sql.push_str(" ORDER BY hit_count DESC, created_at DESC LIMIT ?");
        params_vec.push(Box::new(limit as i64));
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_ref.as_slice(), Self::row_to_immunization)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Bump the violation counter (a run hit the same failure after the
    /// rule was retrieved). None when no rule carries the pattern.
    pub fn immunization_bump_violation(
        &self,
        tenant: &str,
        pattern_hash: &str,
        now: u64,
    ) -> PersistResult<Option<fm_core::ImmunizationRule>> {
        let conn = self.conn()?;
        let n = conn.execute(
            "UPDATE immunization_rule SET violation_count=violation_count+1, \
             updated_at=?1, last_violation_at=?1 WHERE tenant=?2 AND pattern_hash=?3",
            params![now as i64, tenant, pattern_hash],
        )?;
        if n == 0 {
            return Ok(None);
        }
        conn.query_row(
            "SELECT * FROM immunization_rule WHERE tenant=?1 AND pattern_hash=?2",
            params![tenant, pattern_hash],
            Self::row_to_immunization,
        )
        .map(Some)
        .map_err(Into::into)
    }

    /// Explicit demotion (idempotent). None when the pattern is unknown.
    pub fn immunization_demote(
        &self,
        tenant: &str,
        pattern_hash: &str,
        now: u64,
    ) -> PersistResult<Option<fm_core::ImmunizationRule>> {
        let conn = self.conn()?;
        let n = conn.execute(
            "UPDATE immunization_rule SET status='demoted', updated_at=?1 \
             WHERE tenant=?2 AND pattern_hash=?3 AND status='active'",
            params![now as i64, tenant, pattern_hash],
        )?;
        if n == 0 {
            // Already demoted (idempotent) or unknown pattern — distinguish.
            let exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM immunization_rule WHERE tenant=?1 AND pattern_hash=?2",
                params![tenant, pattern_hash],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Ok(None);
            }
        }
        conn.query_row(
            "SELECT * FROM immunization_rule WHERE tenant=?1 AND pattern_hash=?2",
            params![tenant, pattern_hash],
            Self::row_to_immunization,
        )
        .map(Some)
        .map_err(Into::into)
    }

    /// 按 session_id 批量软删 (issue #2 delete_scope)。返被 tombstone 行数。
    /// scope 在 engine 层即 session_id (MemoryItem.session_id 字段), 故此处按 session_id 过滤。
    /// 不删向量 (向量由 reconcile/compact 回收), 仅 tombstone 元数据, 与单条 delete_memory 一致语义。
    pub fn delete_by_session(&self, session_id: &str) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n = conn.execute(
            "UPDATE memory_item SET tombstone=1 WHERE session_id=?1 AND tombstone=0",
            params![session_id],
        )?;
        Ok(n as u64)
    }

    /// 取某 session 下所有非 tombstone 记忆 (issue #2: delete_scope 需清对应向量 + list-ids)。
    pub fn list_by_session(&self, session_id: &str) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM memory_item WHERE session_id=?1 AND tombstone=0 ORDER BY turn_idx ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #16: 按 tenant + session 列记忆 (delete_scope 多租户作用域, 逐条删向量用)。
    pub fn list_by_session_tenant(
        &self,
        session_id: &str,
        tenant: &str,
    ) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM memory_item WHERE session_id=?1 AND tenant=?2 AND tombstone=0 \
             ORDER BY turn_idx ASC",
        )?;
        let rows = stmt.query_map(params![session_id, tenant], |r| {
            row_to_memory(r, self.cipher.as_ref())
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #16: 按 tenant + session 批量软删 (delete_scope RPC 多租户作用域)。
    pub fn delete_by_session_tenant(&self, session_id: &str, tenant: &str) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n = conn.execute(
            "UPDATE memory_item SET tombstone=1 WHERE session_id=?1 AND tenant=?2 AND tombstone=0",
            params![session_id, tenant],
        )?;
        Ok(n as u64)
    }

    /// #16: 按 tenant + session 计数 (count RPC 多租户作用域)。
    pub fn count_by_session_tenant(
        &self,
        session_id: Option<&str>,
        tenant: &str,
    ) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n: i64 = match session_id {
            Some(s) => conn.query_row(
                "SELECT COUNT(*) FROM memory_item WHERE tombstone=0 AND tenant=?1 AND session_id=?2",
                params![tenant, s],
                |row| row.get(0),
            )?,
            None => conn.query_row(
                "SELECT COUNT(*) FROM memory_item WHERE tombstone=0 AND tenant=?1",
                params![tenant],
                |row| row.get(0),
            )?,
        };
        Ok(n as u64)
    }

    /// 按 session_id 计数 (issue #2 count 带 scope 过滤)。空 session_id → 全量 (走 count())。
    pub fn count_by_session(&self, session_id: Option<&str>) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n: i64 = match session_id {
            Some(s) => conn.query_row(
                "SELECT COUNT(*) FROM memory_item WHERE tombstone=0 AND session_id=?1",
                params![s],
                |row| row.get(0),
            )?,
            None => conn.query_row(
                "SELECT COUNT(*) FROM memory_item WHERE tombstone=0",
                [],
                |row| row.get(0),
            )?,
        };
        Ok(n as u64)
    }

    pub fn touch_access(&self, id: &str, now_ts: u64) -> PersistResult<()> {
        let conn = self.conn()?;
        // §3.6: AND tombstone=0 — 不 bump 已软删记忆的 access_count。
        // 旧版无此守卫: retrieve 快照读到活记忆 X 后, 并发 delete tombstone X, touch 仍 bump 其计数;
        // 若后续 unmerge 恢复 X, 膨胀计数残留, 污染 should_promote (查 access_count >= 阈值)。
        conn.execute(
            "UPDATE memory_item SET access_count=access_count+1, last_accessed_timestamp=?1 \
             WHERE id=?2 AND tombstone=0",
            params![now_ts as i64, id],
        )?;
        Ok(())
    }

    /// 批量 touch_access (L2: 一次 retrieve 对 N 条命中逐条单行写 → 改单次批量 UPDATE)。
    /// 去重后 `WHERE id IN (...)` 一次写, 降 N 次 SQLite 写为 1 次。每条 access_count +1 (相对更新, 防丢失更新)。
    pub fn touch_access_batch(&self, ids: &[String], now_ts: u64) -> PersistResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        // 去重 (同 id 多 turn 命中只 +1, "检索会话"计次而非"命中 turn"计次)。
        let mut seen = std::collections::HashSet::new();
        let unique: Vec<&str> = ids
            .iter()
            .filter(|id| seen.insert(id.as_str()))
            .map(|id| id.as_str())
            .collect();
        if unique.is_empty() {
            return Ok(());
        }
        let conn = self.conn()?;
        // rusqlite 无绑定数组 → 用 IN (?, ?, ...) 拼占位。
        let placeholders: Vec<String> = (0..unique.len()).map(|_| "?".to_string()).collect();
        let sql = format!(
            // §3.6: AND tombstone=0 — 批量 touch 不 bump 已软删记忆 (同 touch_access 守卫)。
            "UPDATE memory_item SET access_count=access_count+1, last_accessed_timestamp=?1 \
             WHERE id IN ({}) AND tombstone=0",
            placeholders.join(", ")
        );
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(unique.len() + 1);
        params_vec.push(Box::new(now_ts as i64));
        for id in &unique {
            params_vec.push(Box::new((*id).to_string()));
        }
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();
        conn.execute(&sql, params_refs.as_slice())?;
        Ok(())
    }

    pub fn record_consolidation(
        &self,
        report: &ConsolidationReport,
        started_at: u64,
    ) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO consolidation_log(started_at,elapsed_ms,dropped,promoted,merged,summarized,reextracted,reconciled) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                started_at as i64,
                report.elapsed_ms as i64,
                report.dropped as i64,
                report.promoted as i64,
                report.merged as i64,
                report.summarized as i64,
                report.reextracted as i64,
                report.reconciled as i64,
            ],
        )?;
        for f in &report.failures {
            conn.execute(
                "INSERT INTO reconcile_report(at,memory_id,stage,error) VALUES(?1,?2,?3,?4)",
                params![started_at as i64, f.memory_id, f.stage, f.error],
            )?;
        }
        Ok(())
    }

    pub fn append_wop(&self, op: &str, payload: &str, at: u64) -> PersistResult<i64> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO wop_log(op,payload,at) VALUES(?1,?2,?3)",
            params![op, payload, at as i64],
        )?;
        let seq = conn.last_insert_rowid();
        debug!(seq, op, "wop appended");
        Ok(seq)
    }

    // 返回最大 seq，空表返回 0。follower 拉增量基线。
    pub fn last_wop_seq(&self) -> PersistResult<i64> {
        let conn = self.conn()?;
        let seq: i64 = conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM wop_log", [], |r| {
            r.get(0)
        })?;
        Ok(seq)
    }

    // 增量拉取 seq > since 的 wop 条目，按 seq 升序，最多 limit 条。leader→follower 复制读路径。
    pub fn list_wop_since(&self, since_seq: i64, limit: usize) -> PersistResult<Vec<WopEntry>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT seq,op,payload,at FROM wop_log WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since_seq, limit as i64], |row| {
            Ok(WopEntry {
                seq: row.get(0)?,
                op: row.get(1)?,
                payload: row.get(2)?,
                at: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// §2.6: 裁剪 seq < before_seq 的 wop 条目, 返回裁剪行数。防死 follower 致 leader wop_log
    /// 无界增长 → 磁盘填满 → append_wop SQLITE_FULL 全局写中断。
    /// 仅保留所有 follower 未消费的增量 (before_seq = 各 follower 已确认 seq 的最小值)。
    /// opt-in: 调方据 FUSION_MEMORY_WOP_RETENTION 决定是否裁剪 (默认不裁, 保守防丢增量)。
    pub fn prune_wop_before(&self, before_seq: i64) -> PersistResult<usize> {
        let conn = self.conn()?;
        let n = conn.execute("DELETE FROM wop_log WHERE seq < ?1", params![before_seq])?;
        if n > 0 {
            info!(pruned = n, before_seq, "wop_log pruned (§2.6 retention)");
        }
        Ok(n)
    }

    pub fn record_merge(
        &self,
        source_id: &str,
        target_id: &str,
        reason: &str,
        at: u64,
    ) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO merge_log(at,source_id,target_id,reason) VALUES(?1,?2,?3,?4)",
            params![at as i64, source_id, target_id, reason],
        )?;
        Ok(())
    }

    /// 插入实体关系边 (PRD §7.4)。INSERT OR IGNORE 去重。
    pub fn put_relation(
        &self,
        src: &str,
        dst: &str,
        rel_type: &str,
        weight: f64,
        rule_priority: i64,
        first_seen: u64,
    ) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR IGNORE INTO relation(src,dst,rel_type,weight,rule_priority,first_seen) \
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![src, dst, rel_type, weight, rule_priority, first_seen as i64],
        )?;
        Ok(())
    }

    /// 取某实体的直接邻居 (1-hop)。供对齐/图遍历用。
    pub fn list_relations_from(&self, src: &str) -> PersistResult<Vec<(String, String, f64)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT dst, rel_type, weight FROM relation WHERE src=?1")?;
        let rows = stmt.query_map(params![src], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// N-hop 可达节点 (WITH RECURSIVE CTE)。PRD §7.2 graph_affinity, B4 N 跳上限。
    /// 返回 (node_id, hop) — 从 start 出发 hop_limit 跳内可达的所有 entity id。
    /// P4: 稠密图递归 CTE 扇出无度上限, hop_limit=2 仍可达数千节点。加 LIMIT 早终止
    /// (graph_affinity 只取最近 hop 的 0.5^h, 远端节点贡献指数衰减, 截断无损评分精度)。
    pub fn n_hop_reachable(
        &self,
        start: &str,
        hop_limit: usize,
    ) -> PersistResult<Vec<(String, usize)>> {
        let conn = self.conn()?;
        let sql = r"WITH RECURSIVE hop(lvl, node) AS (
  SELECT 0, ?1
  UNION ALL
  SELECT h.lvl+1, r.dst FROM hop h JOIN relation r ON r.src=h.node
  WHERE h.lvl < ?2
)
SELECT DISTINCT node, MIN(lvl) AS first_hop FROM hop WHERE node != ?1 GROUP BY node
ORDER BY first_hop ASC LIMIT ?3";
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(
            params![start, hop_limit as i64, N_HOP_RESULT_LIMIT],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize)),
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 按 entity_type 查全部实体 (id, name, aliases) (规则对齐用)。
    pub fn list_entities_by_type(
        &self,
        entity_type: &str,
    ) -> PersistResult<Vec<(String, String, String)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT id, name, aliases FROM entity WHERE entity_type=?1")?;
        let rows = stmt.query_map(params![entity_type], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 更新实体别名 (LLM 候选写入, A5: 仅候选不作判定)。
    pub fn append_entity_alias(&self, entity_id: &str, alias: &str) -> PersistResult<()> {
        let conn = self.conn()?;
        // §3.17: 旧版 .ok() 把 SQLITE_BUSY 吞成 None → 别名静默丢失; .unwrap_or_default() 把坏 JSON 吞成空 → 旧别名覆盖丢失。
        // 改: 区分 QueryReturnedNoRows (实体不存在, 正常 None) vs 真错误 (含 Busy) 上抛; 坏 JSON warn 留痕不静默。
        let row: Option<String> = match conn.query_row(
            "SELECT aliases FROM entity WHERE id=?1",
            params![entity_id],
            |row| row.get(0),
        ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(aliases_json) = row {
            let mut aliases: Vec<String> = match serde_json::from_str(&aliases_json) {
                Ok(v) => v,
                Err(e) => {
                    warn!(
                        entity_id = %entity_id,
                        error = %e,
                        "append_entity_alias: aliases JSON corrupt, resetting to empty"
                    );
                    Vec::new()
                }
            };
            if !aliases.iter().any(|a| a.eq_ignore_ascii_case(alias)) {
                aliases.push(alias.to_string());
                let new_json = serde_json::to_string(&aliases)?;
                conn.execute(
                    "UPDATE entity SET aliases=?1 WHERE id=?2",
                    params![new_json, entity_id],
                )?;
            }
        }
        Ok(())
    }

    // ---- M3: consolidate saga 支撑方法 ----

    /// 上次 consolidate 的 started_at (增量扫描边界)。无记录返 0。
    pub fn last_consolidate_at(&self) -> PersistResult<u64> {
        let conn = self.conn()?;
        // §3.5: 旧版 .ok().unwrap_or(0) 把 SQLITE_BUSY 吞成 0 → 调用方误判"从未 consolidate"
        // → 每次都全表扫重算 (consolidate 突发忙时退化为 O(N) 扫描, 越忙越慢)。
        // 改: 区分无记录 (MAX 返 NULL→row.get(0) 对 Option<i64> 得 None, 或空表 QueryReturnedNoRows) vs 真错误上抛。
        let at: Option<i64> =
            match conn.query_row("SELECT MAX(started_at) FROM consolidation_log", [], |row| {
                row.get(0)
            }) {
                Ok(v) => v,
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(e) => return Err(e.into()),
            };
        Ok(at.unwrap_or(0) as u64)
    }

    /// 增量变更集: last_accessed 或 created > since 的非 tombstone 记忆。B4。
    pub fn list_changed_since(&self, since: u64) -> PersistResult<Vec<MemoryItem>> {
        self.list_changed_since_scoped(since, &NamespaceFilter::default())
    }

    /// issue #21: 增量变更集 + namespace 可见域过滤 (作用域 consolidate 用)。
    pub fn list_changed_since_scoped(
        &self,
        since: u64,
        ns: &NamespaceFilter,
    ) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let (pred, ns_params) = ns_predicate(ns, 2)?;
        let sql = format!(
            "SELECT * FROM memory_item WHERE tombstone=0 \
             AND (last_accessed_timestamp > ?1 OR created_timestamp > ?1){pred} \
             ORDER BY created_timestamp ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(since as i64)];
        bound.extend(
            ns_params
                .into_iter()
                .map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
        );
        let refs: Vec<&dyn rusqlite::ToSql> = bound.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |r| row_to_memory(r, self.cipher.as_ref()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 全部已 tombstone 记忆 (reconcile 物理删候选)。
    pub fn list_tombstoned(&self) -> PersistResult<Vec<MemoryItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT * FROM memory_item WHERE tombstone=1")?;
        let rows = stmt.query_map([], |r| row_to_memory(r, self.cipher.as_ref()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 物理删 memory_item + 显式级联 memory_entity (reconcile 三库一致后调用, §8.4)。
    /// 旧版仅删 memory_item 依赖 FK ON DELETE CASCADE, 但 PRAGMA foreign_keys 仅在
    /// init_conn 单连接开启, 跨连接/未来变体不保证 → 显式 DELETE memory_entity 双保险。
    pub fn physical_delete(&self, id: &str) -> PersistResult<()> {
        let mut conn = self.conn_mut()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM memory_entity WHERE memory_id=?1", params![id])?;
        tx.execute("DELETE FROM memory_item WHERE id=?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    /// 全部 merge_log (fm-cli unmerge 列表用)。
    pub fn list_merge_log(&self) -> PersistResult<Vec<MergeLogEntry>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare("SELECT id,at,source_id,target_id,reason FROM merge_log ORDER BY id DESC")?;
        let rows = stmt.query_map([], |row| {
            Ok(MergeLogEntry {
                id: row.get::<_, i64>(0)? as u64,
                at: row.get::<_, i64>(1)? as u64,
                source_id: row.get(2)?,
                target_id: row.get(3)?,
                reason: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 回滚单次合并: 删 merge_log 行, 返回 (source_id,target_id) 供引擎恢复 source。
    pub fn unmerge(&self, merge_id: u64) -> PersistResult<Option<(String, String)>> {
        let conn = self.conn()?;
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT source_id,target_id FROM merge_log WHERE id=?1",
                params![merge_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let Some((src, tgt)) = row else {
            return Ok(None);
        };
        conn.execute(
            "DELETE FROM merge_log WHERE id=?1",
            params![merge_id as i64],
        )?;
        Ok(Some((src, tgt)))
    }

    /// 追加 reconcile_report 记录 (跨库对账差异/失败项)。
    pub fn append_reconcile(
        &self,
        at: u64,
        memory_id: &str,
        stage: &str,
        error: &str,
    ) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO reconcile_report(at,memory_id,stage,error) VALUES(?1,?2,?3,?4)",
            params![at as i64, memory_id, stage, error],
        )?;
        Ok(())
    }

    /// M2 #40: pending 实体抽取行数 (entities_pending=1, 未 tombstone)。
    /// dreaming 调度触发条件的数据源。
    pub fn count_pending(&self) -> PersistResult<u64> {
        let conn = self.conn()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memory_item WHERE entities_pending=1 AND tombstone=0",
            [],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    /// P1-3: 追加审计日志 (核心路径 who/when/what)。失败仅 warn 不阻断核心路径。
    /// #57: revoke-by-metadata — 按元数据组合 tombstone 匹配行 (AND 语义), 返回撤销条数。
    /// 不清向量 (tombstone 后 consolidate reconcile 物理删, 与显式 delete 同语义)。
    pub fn revoke_by_meta(&self, f: &fm_core::RevokeFilter, tenant: &str) -> PersistResult<u64> {
        f.validate().map_err(PersistError::Revoke)?;
        let mut sql =
            String::from("UPDATE memory_item SET tombstone=1 WHERE tombstone=0 AND tenant=?1");
        let mut params_vec: Vec<String> = vec![tenant.to_string()];
        let mut idx = 2usize;
        for (col, val) in [
            ("scope", &f.scope),
            ("authority", &f.authority),
            ("persistence", &f.persistence),
        ] {
            if let Some(v) = val {
                sql.push_str(&format!(" AND {col}=?{idx}"));
                params_vec.push(v.clone());
                idx += 1;
            }
        }
        if let Some(s) = &f.session_id {
            sql.push_str(&format!(" AND session_id=?{idx}"));
            params_vec.push(s.clone());
            idx += 1;
        }
        if let Some(n) = &f.namespace {
            sql.push_str(&format!(" AND namespace=?{idx}"));
            params_vec.push(n.clone());
        }
        let conn = self.conn_mut()?;
        let n = conn.execute(&sql, rusqlite::params_from_iter(params_vec.iter()))? as u64;
        tracing::info!(revoked = n, "revoke_by_meta");
        Ok(n)
    }

    /// #58: 新增读授权 (幂等, OR IGNORE)。
    pub fn add_share_grant(&self, g: &fm_core::ShareGrant) -> PersistResult<()> {
        let conn = self.conn_mut()?;
        conn.execute(
            "INSERT OR IGNORE INTO share_grant(grantor_key,grantee_key,namespace,created_at) VALUES(?1,?2,?3,?4)",
            rusqlite::params![g.grantor_key, g.grantee_key, g.namespace, g.created_at as i64],
        )?;
        Ok(())
    }

    /// #58: 撤销读授权, 返回删除行数。
    pub fn remove_share_grant(
        &self,
        grantor_key: &str,
        grantee_key: &str,
        namespace: &str,
    ) -> PersistResult<u64> {
        let conn = self.conn_mut()?;
        let n = conn.execute(
            "DELETE FROM share_grant WHERE grantor_key=?1 AND grantee_key=?2 AND namespace=?3",
            rusqlite::params![grantor_key, grantee_key, namespace],
        )?;
        Ok(n as u64)
    }

    /// #58: 列 grantee 在某 namespace 的全部授权 (agent 检索时展开 extra_keys)。
    pub fn list_share_grants(
        &self,
        grantee_key: &str,
        namespace: &str,
    ) -> PersistResult<Vec<fm_core::ShareGrant>> {
        let conn = self.conn_mut()?;
        let mut stmt = conn.prepare(
            "SELECT grantor_key,grantee_key,namespace,created_at FROM share_grant \
             WHERE grantee_key=?1 AND namespace=?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(rusqlite::params![grantee_key, namespace], |r| {
            Ok(fm_core::ShareGrant {
                grantor_key: r.get(0)?,
                grantee_key: r.get(1)?,
                namespace: r.get(2)?,
                created_at: r.get::<_, i64>(3)?.max(0) as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// #57: 准入门会话冗余检查用 — 列同 session 活跃记忆内容, 上限 limit。
    pub fn list_active_by_session(
        &self,
        session_id: &str,
        limit: usize,
    ) -> PersistResult<Vec<String>> {
        let conn = self.conn_mut()?;
        let mut stmt = conn.prepare(
            "SELECT content FROM memory_item WHERE session_id=?1 AND tombstone=0 \
             ORDER BY created_timestamp DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![session_id, limit as i64], |r| r.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn append_audit(
        &self,
        at: u64,
        actor: &str,
        action: &str,
        target_id: &str,
        detail: &str,
    ) -> PersistResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO audit_log(at,actor,action,target_id,detail) VALUES(?1,?2,?3,?4,?5)",
            params![at as i64, actor, action, target_id, detail],
        )?;
        Ok(())
    }

    /// P1-3: 列审计日志 (fm-cli audit 用)。limit=None → 全量 (倒序)。
    pub fn list_audit(&self, limit: Option<u64>) -> PersistResult<Vec<AuditLogEntry>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id,at,actor,action,target_id,detail FROM audit_log ORDER BY id DESC LIMIT ?1",
        )?;
        let row_to_audit = |r: &rusqlite::Row| -> rusqlite::Result<AuditLogEntry> {
            Ok(AuditLogEntry {
                id: r.get::<_, i64>(0)? as u64,
                at: r.get::<_, i64>(1)? as u64,
                actor: r.get(2)?,
                action: r.get(3)?,
                target_id: r.get(4)?,
                detail: r.get(5)?,
            })
        };
        // limit=None → 用 i64::MAX 等价全量 (倒序 + LIMIT MAX), 避免双 SQL 分支。
        let lim = limit.unwrap_or(i64::MAX as u64) as i64;
        let rows = stmt.query_map(params![lim], row_to_audit)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

/// merge_log 条目 (fm-cli unmerge 展示用)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeLogEntry {
    pub id: u64,
    pub at: u64,
    pub source_id: String,
    pub target_id: String,
    pub reason: String,
}

// wop_log 条目 (leader→follower 复制传输单元)。PRD §16 wop_log replay。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WopEntry {
    pub seq: i64,
    pub op: String,
    pub payload: String,
    pub at: i64,
}

/// P1-3: audit_log 条目 (核心路径 who/when/what, fm-cli audit 展示用)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub id: u64,
    pub at: u64,
    pub actor: String,
    pub action: String,
    pub target_id: String,
    pub detail: String,
}

const _: () = {
    // 占位：保证 entities_json 列名常量可见（避免未来误删）
};

/// issue #21: namespace 可见域 SQL 谓词。`base` = 下一个可用占位符编号。
/// 返回 (追加到 WHERE 后的谓词, 需绑定在其前参数之后的键值)。空 namespace = 无谓词 (旧行为)。
/// 未知 namespace 值 fail-closed 报错, 不静默放行 (防越权读其他作用域)。
fn ns_predicate(ns: &NamespaceFilter, base: usize) -> PersistResult<(String, Vec<String>)> {
    use fm_core::namespace::{
        is_valid_namespace, NS_AGENT, NS_LOCAL, NS_PLAYBOOK, NS_PROJECT, NS_TEAM, NS_USER,
    };
    if !ns.is_active() {
        return Ok((String::new(), Vec::new()));
    }
    if !is_valid_namespace(&ns.namespace) {
        return Err(PersistError::Namespace(ns.namespace.clone()));
    }
    let key_placeholder = format!("?{base}");
    let mut key_params: Vec<String> = Vec::new();
    let pred = match ns.namespace.as_str() {
        NS_USER => {
            if ns.key.is_empty() {
                " AND namespace='user'".to_string()
            } else {
                key_params.push(ns.key.clone());
                format!(" AND namespace='user' AND namespace_key={key_placeholder}")
            }
        }
        NS_PROJECT => {
            if ns.key.is_empty() {
                " AND (namespace='project' OR namespace='user')".to_string()
            } else {
                key_params.push(ns.key.clone());
                format!(
                    " AND ((namespace='project' AND namespace_key={key_placeholder}) OR namespace='user')"
                )
            }
        }
        NS_LOCAL => {
            if ns.key.is_empty() {
                " AND namespace='local'".to_string()
            } else {
                key_params.push(ns.key.clone());
                format!(" AND namespace='local' AND namespace_key={key_placeholder}")
            }
        }
        // #58: agent 命名空间默认隔离 — 只见自己 key (+ 显式授权 extra_keys)。
        NS_AGENT => {
            let mut keys = Vec::new();
            if !ns.key.is_empty() {
                keys.push(ns.key.clone());
            }
            keys.extend(ns.extra_keys.iter().cloned());
            if keys.is_empty() {
                " AND namespace='agent'".to_string()
            } else {
                let placeholders: Vec<String> = keys
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!("?{}", base + i))
                    .collect();
                key_params.extend(keys);
                format!(
                    " AND namespace='agent' AND namespace_key IN ({})",
                    placeholders.join(",")
                )
            }
        }
        // #58: playbook 共享仓库租户内全员可见 (key = 发布者署名, 不过滤)。
        NS_PLAYBOOK => " AND namespace='playbook'".to_string(),
        // #64: team 命名空间按 key 隔离 — 同 team (key) 共享, key 空 = tier 内全部。
        NS_TEAM => {
            if ns.key.is_empty() {
                " AND namespace='team'".to_string()
            } else {
                key_params.push(ns.key.clone());
                format!(" AND namespace='team' AND namespace_key={key_placeholder}")
            }
        }
        // is_valid_namespace 已挡, 此处不可达; 保守 fail-closed。
        _ => return Err(PersistError::Namespace(ns.namespace.clone())),
    };
    Ok((pred, key_params))
}

/// M1 #39: build FTS5 MATCH expression from free text.
/// Two term tracks per whitespace token: the raw token (punctuated forms like
/// "QF-7" are exactly the codenames the keyword path targets) AND its
/// alphanumeric runs ("lab-router?" trailing punctuation must not glue onto the
/// rare term and starve the BM25 arm). Terms <3 chars dropped — trigram minimum.
/// Terms are double-quoted (FTS5 string syntax) and joined with OR, deduped.
/// Empty result = caller should skip the FTS arm.
fn fts_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for tok in query.split_whitespace() {
        let tok = tok.trim_matches('"');
        if tok.chars().count() >= 3 && !terms.contains(&tok.to_string()) {
            terms.push(tok.to_string());
        }
        for part in tok.split(|c: char| !c.is_alphanumeric()) {
            if part.chars().count() >= 3 && !terms.iter().any(|t| t == part) {
                terms.push(part.to_string());
            }
        }
    }
    terms
        .into_iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect()
}

fn row_to_memory(
    row: &rusqlite::Row,
    cipher: Option<&crate::crypto::Cipher>,
) -> rusqlite::Result<MemoryItem> {
    let id: String = row.get("id")?;
    let memory_type_str: String = row.get("memory_type")?;
    let tier_str: String = row.get("tier")?;
    let raw_entities: String = row.get("entities_json")?;
    // v1.0.0 B-1: 解密 content + entities_json (无 cipher / 无 enc 前缀 → 原样, 兼容旧行)。
    let entities_json = crate::crypto::decrypt_field(cipher, &raw_entities);
    // §3.2: 坏 JSON 静默成空实体 → 图边消失但源记忆仍指旧 vector_ref, consolidate 当新鲜 episodic 处理。
    // 改: 坏 JSON warn 留痕 (仍降级空 Vec 保服务连续, 不 panic), 运维可据 warn 定位损坏行。
    let entities: Vec<EntityNode> = match serde_json::from_str(&entities_json) {
        Ok(v) => v,
        Err(e) => {
            warn!(id = %id, error = %e, "row_to_memory: entities_json corrupt, degraded to empty");
            Vec::new()
        }
    };
    let tombstone_i: i64 = row.get("tombstone")?;
    let pending_i: i64 = row.get("entities_pending")?;
    // §3.2: 未知 enum 字符串静默降级默认 → 记忆语义被改写 (Procedural 被截断成 Episodic)。
    // 改: 未知值 warn 留痕 (仍降级默认保服务连续)。
    let memory_type = match MemoryType::parse(&memory_type_str) {
        Some(t) => t,
        None => {
            warn!(
                id = %id,
                raw = %memory_type_str,
                "row_to_memory: unknown memory_type, degraded to Episodic"
            );
            MemoryType::Episodic
        }
    };
    let tier = match MemoryTier::parse(&tier_str) {
        Some(t) => t,
        None => {
            warn!(
                id = %id,
                raw = %tier_str,
                "row_to_memory: unknown tier, degraded to Short"
            );
            MemoryTier::Short
        }
    };
    Ok(MemoryItem {
        id,
        interaction_id: row.get("interaction_id")?,
        turn_idx: row.get::<_, i64>("turn_idx")? as u32,
        session_id: row.get("session_id")?,
        tenant: row.get("tenant").unwrap_or_default(),
        namespace: row.get("namespace").unwrap_or_default(),
        namespace_key: row.get("namespace_key").unwrap_or_default(),
        memory_type,
        tier,
        content: crate::crypto::decrypt_field(cipher, &row.get::<_, String>("content")?),
        entities,
        vector_ref: row.get("vector_ref")?,
        weight: row.get("weight")?,
        access_count: row.get::<_, i64>("access_count")? as u64,
        last_accessed_timestamp: row.get::<_, i64>("last_accessed_timestamp")? as u64,
        created_timestamp: row.get::<_, i64>("created_timestamp")? as u64,
        provenance: row.get("provenance")?,
        tombstone: tombstone_i != 0,
        entities_pending: pending_i != 0,
        // M3 #44: 可空列 → Option; NULL = 无窗口 (旧行为)。
        valid_from: row
            .get::<_, Option<i64>>("valid_from")?
            .map(|v| v.max(0) as u64),
        valid_until: row
            .get::<_, Option<i64>>("valid_until")?
            .map(|v| v.max(0) as u64),
        // issue #92: 记录时间 (可空列 → Option; NULL = 无记录时间, 使用 created_timestamp)。
        recorded_at: row
            .get::<_, Option<i64>>("recorded_at")?
            .map(|v| v.max(0) as u64),
        // M6 #45: 巩固产物置信度 + 溯源引用 (坏 JSON 静默降级空, 同 entities_json 语义)。
        confidence: row.get::<_, Option<f64>>("confidence")?.map(|c| c as f32),
        sources: serde_json::from_str(&row.get::<_, String>("sources_json")?).unwrap_or_default(),
        // M5 #46: per-memory ACL owner (旧行 NULL = None)。
        owner: row.get::<_, Option<String>>("owner")?,
        // #57: safety metadata (旧行 DEFAULT 值 = session/self/normal) + 准入裁决。
        scope: row
            .get::<_, String>("scope")
            .ok()
            .and_then(|s| fm_core::SafetyScope::parse(&s))
            .unwrap_or_default(),
        authority: row
            .get::<_, String>("authority")
            .ok()
            .and_then(|s| fm_core::SafetyAuthority::parse(&s))
            .unwrap_or_default(),
        persistence: row
            .get::<_, String>("persistence")
            .ok()
            .and_then(|s| fm_core::SafetyPersistence::parse(&s))
            .unwrap_or_default(),
        admission: {
            let raw: String = row.get::<_, String>("admission_json").unwrap_or_default();
            if raw.is_empty() {
                None
            } else {
                match serde_json::from_str(&raw) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        warn!(error = %e, "row_to_memory: admission_json corrupt, degraded to None");
                        None
                    }
                }
            }
        },
        // #68 B5: cascade-forget stale source annotations (corrupt JSON degrades
        // to empty, same semantics as sources_json).
        stale_sources: serde_json::from_str(
            &row.get::<_, String>("stale_sources_json")
                .unwrap_or_default(),
        )
        .unwrap_or_default(),
        // #72 lesson/guideline pipeline (NULL status = non-guideline row; corrupt
        // status degrades to None like admission_json).
        guideline_status: row
            .get::<_, Option<String>>("guideline_status")
            .unwrap_or(None)
            .filter(|s| matches!(s.as_str(), "trial" | "live" | "rejected")),
        failure_mode: row.get::<_, Option<String>>("failure_mode").unwrap_or(None),
        merge_count: row.get::<_, i64>("merge_count").unwrap_or(0).max(0) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::{ConsolidationFailure, EntityType, MemoryItem};

    fn sample_item(id: &str, ix: &str, turn: u32) -> MemoryItem {
        let mut m = MemoryItem::new_turn_skeleton(
            id.into(),
            ix.into(),
            turn,
            "sess-1".into(),
            String::new(),
            MemoryType::Semantic,
            format!("content-{turn}"),
            1_000 + turn as u64,
        );
        m.tier = MemoryTier::Short;
        m
    }

    fn item_with_content(id: &str, content: &str) -> MemoryItem {
        let mut m = MemoryItem::new_turn_skeleton(
            id.into(),
            format!("ix-{id}"),
            0,
            "sess-1".into(),
            String::new(),
            MemoryType::Semantic,
            content.into(),
            1_000,
        );
        m.tier = MemoryTier::Short;
        m
    }

    // M1 #39: FTS5 keyword path — English token hit.
    #[test]
    fn fts_search_hits_english_token() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&item_with_content("f1", "deploy the kubernetes cluster"))
            .unwrap();
        p.put_memory(&item_with_content("f2", "buy groceries tomorrow"))
            .unwrap();
        let hits = p
            .fts_search("kubernetes", 10, "", &NamespaceFilter::default())
            .unwrap();
        assert_eq!(hits.len(), 1, "only f1 matches: {hits:?}");
        assert_eq!(hits[0].0, "f1");
        let items = p
            .get_by_ids_tenant_scoped(&["f1".into()], "", &NamespaceFilter::default())
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "f1");
    }

    // M1 #39: trigram tokenizer — CJK substring match (unicode61 would miss this).
    // Known limit: terms <3 chars cannot trigram-match (trigram minimum); short common
    // words stay covered by the semantic path. Keyword path targets codenames/long terms.
    #[test]
    fn fts_search_hits_cjk_substring() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&item_with_content("c1", "熔断器 QF-7 部署在机架A3"))
            .unwrap();
        p.put_memory(&item_with_content("c2", "完全无关的内容"))
            .unwrap();
        let hits = p
            .fts_search("QF-7", 10, "", &NamespaceFilter::default())
            .unwrap();
        assert_eq!(hits.len(), 1, "CJK/codename substring hit: {hits:?}");
        assert_eq!(hits[0].0, "c1");
        // 3-char CJK substring
        let hits2 = p
            .fts_search("机架A3", 10, "", &NamespaceFilter::default())
            .unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].0, "c1");
        let hits3 = p
            .fts_search("熔断器", 10, "", &NamespaceFilter::default())
            .unwrap();
        assert_eq!(hits3.len(), 1);
        assert_eq!(hits3[0].0, "c1");
    }

    // M1 #39: terms <3 chars are dropped (trigram minimum) — no crash, no bogus hits.
    #[test]
    fn fts_search_drops_short_terms() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&item_with_content("s1", "ab cd efgh"))
            .unwrap();
        let hits = p
            .fts_search("ab", 10, "", &NamespaceFilter::default())
            .unwrap();
        assert!(hits.is_empty(), "2-char term cannot trigram-match");
    }

    // M1 #39: tombstoned rows are filtered at query time (index row remains, join filters).
    #[test]
    fn fts_search_excludes_tombstoned() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&item_with_content("t1", "unique codename zx-99"))
            .unwrap();
        p.tombstone_memory("t1").unwrap();
        let hits = p
            .fts_search("zx-99", 10, "", &NamespaceFilter::default())
            .unwrap();
        assert!(hits.is_empty(), "tombstoned row must not match: {hits:?}");
    }

    // M1 #39: tenant scoping — tenant A keyword hit must not leak tenant B rows.
    #[test]
    fn fts_search_tenant_scoped() {
        let p = Persist::open_in_memory().unwrap();
        let mut a = item_with_content("ta", "shared keyword alphabravo");
        a.tenant = "tenant-a".into();
        let mut b = item_with_content("tb", "shared keyword alphabravo");
        b.tenant = "tenant-b".into();
        p.put_memory(&a).unwrap();
        p.put_memory(&b).unwrap();
        let hits = p
            .fts_search("alphabravo", 10, "tenant-a", &NamespaceFilter::default())
            .unwrap();
        assert_eq!(hits.len(), 1, "tenant scope enforced: {hits:?}");
        assert_eq!(hits[0].0, "ta");
    }

    // M1 #39 + B-1: cipher mode leaves NO plaintext token index — fts_search returns
    // empty and new puts skip the FTS table entirely.
    #[test]
    fn fts_disabled_under_field_cipher() {
        let cipher = crate::crypto::Cipher::from_raw([7u8; 32]);
        let p = Persist::open_in_memory()
            .expect("open")
            .with_cipher(Some(cipher));
        p.put_memory(&item_with_content("e1", "secret codename zx-42"))
            .unwrap();
        let hits = p
            .fts_search("zx-42", 10, "", &NamespaceFilter::default())
            .unwrap();
        assert!(hits.is_empty(), "cipher mode: no keyword path");
        // raw table must be empty — no plaintext tokens at rest
        let n: i64 = p
            .conn()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM memory_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "no plaintext FTS rows under cipher");
        // and retrieval by id still decrypts fine
        assert_eq!(
            p.get_memory("e1").unwrap().unwrap().content,
            "secret codename zx-42"
        );
    }

    #[test]
    fn put_get_roundtrip() {
        let p = Persist::open_in_memory().unwrap();
        let m = sample_item("m1", "ix1", 0);
        p.put_memory(&m).unwrap();
        let got = p.get_memory("m1").unwrap().unwrap();
        assert_eq!(got.id, "m1");
        assert_eq!(got.interaction_id, "ix1");
        assert_eq!(got.memory_type, MemoryType::Semantic);
        assert_eq!(got.tier, MemoryTier::Short);
        assert_eq!(got.content, "content-0");
        assert!(!got.tombstone);
    }

    #[test]
    fn put_memory_with_entities_writes_memory_entity_rows() {
        // H1 事务: put_memory 带 entity → memory_item + entity + memory_entity 三行同事务落地。
        let p = Persist::open_in_memory().unwrap();
        let mut m = sample_item("m-ent", "ix1", 0);
        m.entities.push(EntityNode::new(
            "ent-a".into(),
            "Entity A".into(),
            EntityType::Tech,
        ));
        p.put_memory(&m).unwrap();
        let got = p.get_memory("m-ent").unwrap().unwrap();
        assert_eq!(got.entities.len(), 1);
        assert_eq!(got.entities[0].id, "ent-a");
        // memory_entity 行存在 (FK 关联)
        let n: i64 = p
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM memory_entity WHERE memory_id=?1",
                params!["m-ent"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "memory_entity 行应写入");
    }

    #[test]
    fn physical_delete_removes_memory_entity_rows() {
        // L3/M1: physical_delete 显式级联 memory_entity (不靠 FK pragma)。
        let p = Persist::open_in_memory().unwrap();
        let mut m = sample_item("m-del", "ix1", 0);
        m.entities.push(EntityNode::new(
            "ent-b".into(),
            "Entity B".into(),
            EntityType::Tech,
        ));
        p.put_memory(&m).unwrap();
        p.physical_delete("m-del").unwrap();
        assert!(p.get_memory("m-del").unwrap().is_none(), "memory_item 应删");
        let n: i64 = p
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM memory_entity WHERE memory_id=?1",
                params!["m-del"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "memory_entity 行应随 physical_delete 级联删");
    }

    #[test]
    fn touch_access_batch_dedup_and_increment() {
        // L2: 批量 touch 去重 + 每条 access_count +1。
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item("a", "ix", 0)).unwrap();
        p.put_memory(&sample_item("b", "ix", 1)).unwrap();
        // 含重复 id "a" 两次 → 去重后 "a" 只 +1。
        let ids = vec!["a".to_string(), "b".to_string(), "a".to_string()];
        p.touch_access_batch(&ids, 5000).unwrap();
        let ga = p.get_memory("a").unwrap().unwrap();
        let gb = p.get_memory("b").unwrap().unwrap();
        assert_eq!(ga.access_count, 1, "重复 id 去重后应只 +1");
        assert_eq!(gb.access_count, 1);
        assert_eq!(ga.last_accessed_timestamp, 5000);
        // 再 batch 一次 → 累计 2。
        p.touch_access_batch(&["a".to_string(), "b".to_string()], 6000)
            .unwrap();
        assert_eq!(p.get_memory("a").unwrap().unwrap().access_count, 2);
        assert_eq!(p.get_memory("b").unwrap().unwrap().access_count, 2);
        // 空切片不报错。
        assert!(p.touch_access_batch(&[], 7000).is_ok());
    }

    // HARN-001: interaction-level metadata (quarantined/origin/scan_rules) must
    // roundtrip so retrieval can recover quarantine flags written at commit.
    #[test]
    fn interaction_meta_roundtrip_and_upsert() {
        let p = Persist::open_in_memory().unwrap();
        assert_eq!(p.get_interaction_meta("ix-1").unwrap(), None);
        p.put_interaction_meta("ix-1", "t1", r#"{"quarantined":true}"#)
            .unwrap();
        let got = p.get_interaction_meta("ix-1").unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(v["quarantined"], serde_json::json!(true));
        p.put_interaction_meta("ix-1", "t1", r#"{"quarantined":false}"#)
            .unwrap();
        let got2 = p.get_interaction_meta("ix-1").unwrap().unwrap();
        let v2: serde_json::Value = serde_json::from_str(&got2).unwrap();
        assert_eq!(v2["quarantined"], serde_json::json!(false));
        assert_eq!(p.get_interaction_meta("ix-2").unwrap(), None);
    }

    #[test]
    fn list_by_interaction_orders_by_turn() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item("a", "ix", 2)).unwrap();
        p.put_memory(&sample_item("b", "ix", 0)).unwrap();
        p.put_memory(&sample_item("c", "ix", 1)).unwrap();
        let items = p.list_by_interaction("ix").unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].turn_idx, 0);
        assert_eq!(items[1].turn_idx, 1);
        assert_eq!(items[2].turn_idx, 2);
    }

    #[test]
    fn tombstone_excludes_from_list() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item("a", "ix", 0)).unwrap();
        p.put_memory(&sample_item("b", "ix", 1)).unwrap();
        p.tombstone_memory("a").unwrap();
        let items = p.list_by_interaction("ix").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "b");
        let got = p.get_memory("a").unwrap();
        // tombstone 行仍在，但 list_by_interaction 过滤 tombstone=0
        assert!(got.is_some());
    }

    #[test]
    fn count_and_access() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item("a", "ix", 0)).unwrap();
        p.put_memory(&sample_item("b", "ix", 1)).unwrap();
        assert_eq!(p.count().unwrap(), 2);
        p.touch_access("a", 9999).unwrap();
        let got = p.get_memory("a").unwrap().unwrap();
        assert_eq!(got.access_count, 1);
        assert_eq!(got.last_accessed_timestamp, 9999);
    }

    fn sample_item_session(id: &str, ix: &str, turn: u32, session: &str) -> MemoryItem {
        let mut m = MemoryItem::new_turn_skeleton(
            id.into(),
            ix.into(),
            turn,
            session.into(),
            String::new(),
            MemoryType::Semantic,
            format!("content-{turn}"),
            1_000 + turn as u64,
        );
        m.tier = MemoryTier::Short;
        m
    }

    #[test]
    fn list_count_delete_by_session() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item_session("a", "ix1", 0, "sess-A"))
            .unwrap();
        p.put_memory(&sample_item_session("b", "ix1", 1, "sess-A"))
            .unwrap();
        p.put_memory(&sample_item_session("c", "ix2", 0, "sess-B"))
            .unwrap();
        // list_by_session
        let a = p.list_by_session("sess-A").unwrap();
        assert_eq!(a.len(), 2);
        assert!(a.iter().all(|m| m.session_id == "sess-A"));
        // count_by_session: 全量 vs 按 session
        assert_eq!(p.count_by_session(None).unwrap(), 3);
        assert_eq!(p.count_by_session(Some("sess-A")).unwrap(), 2);
        assert_eq!(p.count_by_session(Some("sess-B")).unwrap(), 1);
        assert_eq!(p.count_by_session(Some("sess-Z")).unwrap(), 0);
        // delete_by_session: tombstone sess-A 2 条, sess-B 不动
        let n = p.delete_by_session("sess-A").unwrap();
        assert_eq!(n, 2);
        assert_eq!(p.count_by_session(Some("sess-A")).unwrap(), 0);
        assert_eq!(p.count_by_session(Some("sess-B")).unwrap(), 1);
        assert_eq!(p.count().unwrap(), 1);
        // 幂等: 再删 sess-A 已无活记忆, 返 0
        assert_eq!(p.delete_by_session("sess-A").unwrap(), 0);
    }

    #[test]
    fn entities_persisted() {
        let p = Persist::open_in_memory().unwrap();
        let mut m = sample_item("e1", "ix", 0);
        m.entities.push(EntityNode::new(
            "ent-1".into(),
            "Rust".into(),
            EntityType::Tech,
        ));
        p.put_memory(&m).unwrap();
        let got = p.get_memory("e1").unwrap().unwrap();
        assert_eq!(got.entities.len(), 1);
        assert_eq!(got.entities[0].name, "Rust");
    }

    #[test]
    fn consolidation_logged() {
        let p = Persist::open_in_memory().unwrap();
        let report = ConsolidationReport {
            dropped: 3,
            promoted: 1,
            elapsed_ms: 42,
            failures: vec![ConsolidationFailure {
                memory_id: "x".into(),
                stage: "merge".into(),
                error: "boom".into(),
            }],
            ..Default::default()
        };
        p.record_consolidation(&report, 1234).unwrap();
        assert_eq!(p.count().unwrap(), 0);
    }

    #[test]
    fn wop_append() {
        let p = Persist::open_in_memory().unwrap();
        let s1 = p.append_wop("commit", "{}", 100).unwrap();
        let s2 = p.append_wop("delete", "{}", 200).unwrap();
        assert_eq!(p.count().unwrap(), 0);
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);
        assert_eq!(p.last_wop_seq().unwrap(), 2);
    }

    #[test]
    fn wop_list_since() {
        let p = Persist::open_in_memory().unwrap();
        assert_eq!(p.last_wop_seq().unwrap(), 0);
        p.append_wop("commit", "a", 100).unwrap();
        p.append_wop("delete", "b", 200).unwrap();
        p.append_wop("commit", "c", 300).unwrap();
        let all = p.list_wop_since(0, 10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].seq, 1);
        assert_eq!(all[0].op, "commit");
        assert_eq!(all[2].payload, "c");
        let tail = p.list_wop_since(1, 10).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].seq, 2);
        let limited = p.list_wop_since(0, 2).unwrap();
        assert_eq!(limited.len(), 2);
    }

    #[test]
    fn last_consolidate_at_default_zero() {
        let p = Persist::open_in_memory().unwrap();
        assert_eq!(p.last_consolidate_at().unwrap(), 0);
    }

    #[test]
    fn last_consolidate_at_tracks_max() {
        let p = Persist::open_in_memory().unwrap();
        p.record_consolidation(&ConsolidationReport::default(), 100)
            .unwrap();
        p.record_consolidation(&ConsolidationReport::default(), 250)
            .unwrap();
        assert_eq!(p.last_consolidate_at().unwrap(), 250);
    }

    #[test]
    fn list_changed_since_filters() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item("a", "ix", 0)).unwrap();
        p.put_memory(&sample_item("b", "ix", 1)).unwrap();
        let since_before = p.last_consolidate_at().unwrap();
        let changed = p.list_changed_since(since_before).unwrap();
        assert_eq!(changed.len(), 2);
        let after_max = 10_000;
        assert!(p.list_changed_since(after_max).unwrap().is_empty());
    }

    #[test]
    fn list_tombstoned_returns_only_tombstoned() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item("a", "ix", 0)).unwrap();
        p.put_memory(&sample_item("b", "ix", 1)).unwrap();
        p.tombstone_memory("a").unwrap();
        let tbs = p.list_tombstoned().unwrap();
        assert_eq!(tbs.len(), 1);
        assert_eq!(tbs[0].id, "a");
        assert!(tbs[0].tombstone);
    }

    #[test]
    fn physical_delete_removes_row() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&sample_item("a", "ix", 0)).unwrap();
        p.physical_delete("a").unwrap();
        assert!(p.get_memory("a").unwrap().is_none());
        assert_eq!(p.count().unwrap(), 0);
    }

    #[test]
    fn merge_log_roundtrip_and_unmerge() {
        let p = Persist::open_in_memory().unwrap();
        p.record_merge("src-1", "tgt-1", "sim", 100).unwrap();
        p.record_merge("src-2", "tgt-2", "entity", 200).unwrap();
        let logs = p.list_merge_log().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].source_id, "src-2");
        assert_eq!(logs[1].source_id, "src-1");

        let first_id = logs[1].id;
        let unmerged = p.unmerge(first_id).unwrap();
        assert_eq!(unmerged, Some(("src-1".into(), "tgt-1".into())));
        assert_eq!(p.list_merge_log().unwrap().len(), 1);
    }

    #[test]
    fn unmerge_missing_id_returns_none() {
        let p = Persist::open_in_memory().unwrap();
        assert_eq!(p.unmerge(9999).unwrap(), None);
    }

    #[test]
    fn append_reconcile_records_row() {
        let p = Persist::open_in_memory().unwrap();
        p.append_reconcile(500, "mem-x", "vector_diff", "dangling")
            .unwrap();
        // 不抛错即视为写入成功；reconcile_report 无独立读 API，靠 record_consolidation
        // failures 路径已验证字段，此处只验证 INSERT 不报错。
        assert!(p.append_reconcile(501, "mem-y", "ok", "").is_ok());
    }

    #[test]
    fn relation_put_list_and_n_hop() {
        let p = Persist::open_in_memory().unwrap();
        p.put_relation("A", "B", "knows", 0.8, 1, 100).unwrap();
        p.put_relation("B", "C", "knows", 0.7, 1, 200).unwrap();
        p.put_relation("C", "D", "knows", 0.6, 1, 300).unwrap();
        let from_a = p.list_relations_from("A").unwrap();
        assert_eq!(from_a.len(), 1);
        assert_eq!(from_a[0].0, "B");

        let one_hop = p.n_hop_reachable("A", 1).unwrap();
        assert_eq!(one_hop.len(), 1);
        assert_eq!(one_hop[0].0, "B");

        let two_hop = p.n_hop_reachable("A", 2).unwrap();
        assert!(two_hop.iter().any(|(n, _)| n == "C"));
        assert!(!two_hop.iter().any(|(n, _)| n == "D"));

        let three_hop = p.n_hop_reachable("A", 3).unwrap();
        assert!(three_hop.iter().any(|(n, _)| n == "D"));
    }

    #[test]
    fn list_entities_by_type_and_alias() {
        let p = Persist::open_in_memory().unwrap();
        let mut m = sample_item("e1", "ix", 0);
        m.entities.push(EntityNode::new(
            "ent-rust".into(),
            "Rust".into(),
            EntityType::Tech,
        ));
        p.put_memory(&m).unwrap();

        let techs = p.list_entities_by_type("Tech").unwrap();
        assert_eq!(techs.len(), 1);
        assert_eq!(techs[0].0, "ent-rust");
        assert_eq!(techs[0].1, "Rust");

        p.append_entity_alias("ent-rust", "Rs").unwrap();
        let after = p.list_entities_by_type("Tech").unwrap();
        assert!(after[0].2.contains("Rs"), "aliases={}", after[0].2);

        // 重复别名去重
        p.append_entity_alias("ent-rust", "rs").unwrap();
        let after2 = p.list_entities_by_type("Tech").unwrap();
        let count = after2[0].2.matches("Rs").count() + after2[0].2.matches("rs").count();
        assert_eq!(count, 1, "alias duplicated: {}", after2[0].2);

        // 不存在的 entity 不抛错
        assert!(p.append_entity_alias("ghost", "x").is_ok());
    }

    // §1.10: init_conn 后 user_version 应 == SCHEMA_VERSION, 重复 open 幂等 (migrate 不重跑)。
    #[test]
    fn migrate_sets_user_version() {
        let p = Persist::open_in_memory().unwrap();
        let c = p.conn().unwrap();
        let v = schema::user_version(&c).unwrap();
        assert_eq!(v, schema::SCHEMA_VERSION);
        // 再 migrate 一次应 no-op (from >= to 早返)
        schema::migrate(&c).unwrap();
        assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
    }

    // #21: v4 加 namespace/namespace_key 列; v3 旧库 migrate 补列 (DROP COLUMN 模拟旧库)。
    #[test]
    fn schema_v4_namespace_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            let cols: Vec<String> = {
                let mut stmt = c
                    .prepare("SELECT name FROM pragma_table_info('memory_item')")
                    .unwrap();
                let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
                rows.map(|r| r.unwrap()).collect()
            };
            assert!(cols.contains(&"namespace".to_string()), "cols={cols:?}");
            assert!(cols.contains(&"namespace_key".to_string()), "cols={cols:?}");
        }
        // 模拟 v3 旧库: 删列 + 回退版本号 → migrate 补列。
        {
            let c = p.conn().unwrap();
            c.execute_batch("DROP INDEX IF EXISTS idx_memory_namespace")
                .unwrap();
            c.execute_batch("ALTER TABLE memory_item DROP COLUMN namespace_key")
                .unwrap();
            c.execute_batch("ALTER TABLE memory_item DROP COLUMN namespace")
                .unwrap();
            c.execute_batch("PRAGMA user_version=3").unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name IN ('namespace','namespace_key')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 2);
        }
    }

    // M3 #44: v6 加 valid_from/valid_until 列; 模拟 v5 旧库 (DROP COLUMN + 回退版本) → migrate 补列。
    #[test]
    fn schema_v6_validity_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            c.execute_batch("ALTER TABLE memory_item DROP COLUMN valid_until")
                .unwrap();
            c.execute_batch("ALTER TABLE memory_item DROP COLUMN valid_from")
                .unwrap();
            c.execute_batch("PRAGMA user_version=5").unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name IN ('valid_from','valid_until')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 2, "v6 columns restored by migrate");
        }
    }

    // #57/#58: v10 加 scope/authority/persistence/admission_json 列 + share_grant 表;
    // 模拟 v9 旧库 (DROP COLUMN + DROP TABLE + 回退版本) → migrate 补齐。
    #[test]
    fn schema_v10_safety_share_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            c.execute_batch(
                "ALTER TABLE memory_item DROP COLUMN admission_json;
                 ALTER TABLE memory_item DROP COLUMN persistence;
                 ALTER TABLE memory_item DROP COLUMN authority;
                 ALTER TABLE memory_item DROP COLUMN scope;
                 DROP TABLE IF EXISTS share_grant;",
            )
            .unwrap();
            c.execute_batch("PRAGMA user_version=9").unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name IN ('scope','authority','persistence','admission_json')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 4, "v10 safety columns restored by migrate");
            // share_grant 表 + 唯一约束 (幂等重复授权)。
            c.execute_batch(
                "INSERT INTO share_grant(grantor_key,grantee_key,namespace,created_at) VALUES('a','b','agent',1);
                 INSERT INTO share_grant(grantor_key,grantee_key,namespace,created_at) VALUES('a','b','agent',2);",
            )
            .unwrap_err();
        }
        // 旧行 DEFAULT 值生效: 旧库行迁移后 scope/authority/persistence = 默认。
        let g = p.list_share_grants("b", "agent").unwrap();
        assert_eq!(g.len(), 1, "unique(grantor,grantee,namespace) dedup");
        assert_eq!(g[0].grantor_key, "a");
    }

    // M6 #45: v7 加 confidence/sources_json 列; 模拟 v6 旧库 (DROP COLUMN + 回退版本) → migrate 补列。
    #[test]
    fn schema_v7_trust_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            c.execute_batch("ALTER TABLE memory_item DROP COLUMN sources_json")
                .unwrap();
            c.execute_batch("ALTER TABLE memory_item DROP COLUMN confidence")
                .unwrap();
            c.execute_batch("PRAGMA user_version=6").unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name IN ('confidence','sources_json')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 2, "v7 columns restored by migrate");
        }
    }

    // M8 #49: v9 修订历史表 — 模拟 v8 旧库 → migrate 建表 (IF NOT EXISTS 幂等)。
    #[test]
    fn schema_v9_revisions_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            c.execute_batch("DROP TABLE memory_revision").unwrap();
            c.execute_batch("PRAGMA user_version=8").unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_revision'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "v9 revision table restored by migrate");
        }
    }

    // M8 #49: 内容变化才记修订 — 重放相同内容不产生重复行。
    #[test]
    fn revision_recorded_on_content_change_only() {
        let p = Persist::open_in_memory().unwrap();
        let mut item = MemoryItem::new_turn_skeleton(
            "r1".into(),
            "ix".into(),
            0,
            "s".into(),
            String::new(),
            MemoryType::Episodic,
            "original content".into(),
            1000,
        );
        p.put_memory(&item).unwrap();
        assert!(
            p.list_revisions("r1", 10).unwrap().is_empty(),
            "first put: no revision"
        );
        // content change → revision snapshot of the old content
        item.content = "updated content".into();
        item.last_accessed_timestamp = 2000;
        p.put_memory(&item).unwrap();
        let revs = p.list_revisions("r1", 10).unwrap();
        assert_eq!(revs.len(), 1, "one revision after content change");
        assert_eq!(revs[0].content, "original content");
        assert_eq!(revs[0].reason, "put");
        // replay identical content → no duplicate revision
        p.put_memory(&item).unwrap();
        assert_eq!(p.list_revisions("r1", 10).unwrap().len(), 1);
    }

    // #72: v12 加 guideline_status/failure_mode/merge_count 列;
    // 模拟 v11 旧库 (DROP COLUMN + 回退版本) → migrate 补齐。
    #[test]
    fn schema_v12_guideline_columns_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            c.execute_batch(
                "ALTER TABLE memory_item DROP COLUMN guideline_status;
                 ALTER TABLE memory_item DROP COLUMN failure_mode;
                 ALTER TABLE memory_item DROP COLUMN merge_count;
                 PRAGMA user_version=11;",
            )
            .unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            for col in ["guideline_status", "failure_mode", "merge_count"] {
                let n: i64 = c
                    .query_row(
                        &format!(
                            "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='{col}'"
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(n, 1, "v12 {col} column restored by migrate");
            }
        }
        // 旧行迁移后 guideline_status 可读为 None, merge_count 默认 0。
        let item = MemoryItem::new_turn_skeleton(
            "oldg".into(),
            "ix".into(),
            0,
            "s".into(),
            String::new(),
            MemoryType::Episodic,
            "legacy row".into(),
            1000,
        );
        p.put_memory(&item).unwrap();
        let got = p.get_memory("oldg").unwrap().unwrap();
        assert!(got.guideline_status.is_none());
        assert!(got.failure_mode.is_none());
        assert_eq!(got.merge_count, 0);
    }

    // #72: guideline 读路径 — lessons_by_mode / guideline_by_mode /
    // list_guidelines (tenant 作用域, tombstone 排除, provenance 过滤)。
    #[test]
    fn guideline_query_helpers() {
        let p = Persist::open_in_memory().unwrap();
        let mut lesson = MemoryItem::new_turn_skeleton(
            "l1".into(),
            "tap-1".into(),
            0,
            "s1".into(),
            String::new(),
            MemoryType::Episodic,
            "read the cursor".into(),
            1000,
        );
        lesson.provenance = Some("lesson".into());
        lesson.failure_mode = Some("pagination".into());
        p.put_memory(&lesson).unwrap();
        // provenance != lesson 的行不算 lesson (普通行同 failure_mode 不干扰)。
        let mut plain = MemoryItem::new_turn_skeleton(
            "p1".into(),
            "ix".into(),
            0,
            "s1".into(),
            String::new(),
            MemoryType::Episodic,
            "plain row".into(),
            1001,
        );
        plain.failure_mode = Some("pagination".into());
        p.put_memory(&plain).unwrap();

        let mut g = MemoryItem::new_turn_skeleton(
            "g1".into(),
            "ix".into(),
            0,
            "s1".into(),
            String::new(),
            MemoryType::Semantic,
            "merged rule".into(),
            1002,
        );
        g.guideline_status = Some("trial".into());
        g.failure_mode = Some("pagination".into());
        g.merge_count = 1;
        p.put_memory(&g).unwrap();

        assert_eq!(p.lessons_by_mode("pagination", "").unwrap().len(), 1);
        assert!(p.guideline_by_mode("pagination", "").unwrap().is_some());
        assert!(p.guideline_by_mode("ghost", "").unwrap().is_none());
        // 全量 list 含 trial guideline; live 过滤不命中。
        assert_eq!(p.list_guidelines(None, "", 50).unwrap().len(), 1);
        assert!(p.list_guidelines(Some("live"), "", 50).unwrap().is_empty());
        assert_eq!(p.list_guidelines(Some("trial"), "", 50).unwrap().len(), 1);
        // tombstone 排除。
        p.tombstone_memory("g1").unwrap();
        assert!(p.guideline_by_mode("pagination", "").unwrap().is_none());
        assert!(p.list_guidelines(None, "", 50).unwrap().is_empty());
        // tenant 隔离: lesson 归 tenant A, tenant B 不可见。
        let mut lt = lesson.clone();
        lt.id = "l2".into();
        lt.tenant = "A".into();
        p.put_memory(&lt).unwrap();
        assert_eq!(p.lessons_by_mode("pagination", "A").unwrap().len(), 1);
        assert!(p.lessons_by_mode("pagination", "B").unwrap().is_empty());
    }

    // #68 B5/B4: v11 加 stale_sources_json 列 + op_ledger/shutdown_state 表;
    // 模拟 v10 旧库 (DROP COLUMN + DROP TABLE + 回退版本) → migrate 补齐。
    #[test]
    fn schema_v11_cascade_ledger_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            c.execute_batch(
                "ALTER TABLE memory_item DROP COLUMN stale_sources_json;
                 DROP TABLE IF EXISTS op_ledger;
                 DROP TABLE IF EXISTS shutdown_state;",
            )
            .unwrap();
            c.execute_batch("PRAGMA user_version=10").unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='stale_sources_json'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "v11 stale_sources_json column restored by migrate");
            let t: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('op_ledger','shutdown_state')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                t, 2,
                "v11 ledger + shutdown_state tables restored by migrate"
            );
        }
        // 旧行 DEFAULT '[]' 生效: 旧库行迁移后 stale_sources 可读且为空。
        let item = MemoryItem::new_turn_skeleton(
            "old1".into(),
            "ix".into(),
            0,
            "s".into(),
            String::new(),
            MemoryType::Episodic,
            "legacy row".into(),
            1000,
        );
        p.put_memory(&item).unwrap();
        assert!(p
            .get_memory("old1")
            .unwrap()
            .unwrap()
            .stale_sources
            .is_empty());
    }

    // #68 B4: ledger raw rows — insert + windowed per-class sums + shutdown upsert.
    #[test]
    fn ledger_rows_and_shutdown_state() {
        let p = Persist::open_in_memory().unwrap();
        let rec = |class: &str, benefit: f64, tax: f64| fm_core::OpCostRecord {
            op: "retrieve".into(),
            class: class.into(),
            memory_id: None,
            benefit,
            tax,
            at: 0,
        };
        p.ledger_insert(&rec("retrieve:default", 1.0, 3.0), "", 1000)
            .unwrap();
        p.ledger_insert(&rec("retrieve:default", 2.0, 3.0), "", 2000)
            .unwrap();
        p.ledger_insert(&rec("retrieve:playbook", 5.0, 1.0), "", 1500)
            .unwrap();
        p.ledger_insert(&rec("retrieve:default", 9.0, 9.0), "t2", 1200)
            .unwrap();
        // window since 1000: default class (tenant "") = 2 ops, net (1+2)-(3+3) = -3
        let sums = p.ledger_class_sums("", 1000).unwrap();
        assert_eq!(sums.len(), 2);
        let (class, ops, benefit, tax) =
            &sums.iter().find(|(c, ..)| c == "retrieve:default").unwrap();
        assert_eq!((class.as_str(), *ops), ("retrieve:default", 2));
        assert!((benefit - 3.0).abs() < 1e-9 && (tax - 6.0).abs() < 1e-9);
        assert!(sums
            .iter()
            .any(|(c, ops, ..)| c == "retrieve:playbook" && *ops == 1));
        // tenant scoping: t2 sees only its own row
        assert_eq!(p.ledger_class_sums("t2", 0).unwrap().len(), 1);
        // window filter: since 1500 excludes the 1000 row → default = 1 op
        assert_eq!(
            p.ledger_class_sums("", 1500)
                .unwrap()
                .iter()
                .find(|(c, ..)| c == "retrieve:default")
                .map(|(_, ops, ..)| *ops)
                .unwrap(),
            1
        );
        // shutdown state upsert + read-back
        assert!(p.shutdown_get("", "retrieve:default").unwrap().is_none());
        p.shutdown_set("", "retrieve:default", true, 3000, "below floor")
            .unwrap();
        let (shutdown, at, reason) = p.shutdown_get("", "retrieve:default").unwrap().unwrap();
        assert!(shutdown && at == 3000 && reason == "below floor");
        p.shutdown_set("", "retrieve:default", false, 4000, "manual reenable")
            .unwrap();
        assert!(!p.shutdown_get("", "retrieve:default").unwrap().unwrap().0);
        assert!(
            p.shutdown_get("t2", "retrieve:default").unwrap().is_none(),
            "tenant isolated"
        );
        assert_eq!(p.shutdown_all("").unwrap().len(), 1);
    }

    // #68 B5: dependents_of — sources_json citations + merge absorption, tenant-scoped.
    #[test]
    fn dependents_of_sources_and_merge() {
        let p = Persist::open_in_memory().unwrap();
        let mk = |id: &str, sources: Vec<String>| {
            let mut m = MemoryItem::new_turn_skeleton(
                id.into(),
                "ix".into(),
                0,
                "s".into(),
                String::new(),
                MemoryType::Semantic,
                format!("content of {id}"),
                1000,
            );
            m.sources = sources;
            m
        };
        p.put_memory(&mk("src", vec![])).unwrap();
        p.put_memory(&mk("dep1", vec!["src".into()])).unwrap();
        p.put_memory(&mk("dep2", vec!["src".into(), "other".into()]))
            .unwrap();
        let mut foreign = mk("dep3", vec!["src".into()]);
        foreign.tenant = "t2".into();
        p.put_memory(&foreign).unwrap();
        // merge absorption: target row exists + absorbed src
        p.put_memory(&mk("merged-target", vec![])).unwrap();
        p.record_merge("src", "merged-target", "test merge", 2000)
            .unwrap();
        let deps = p.dependents_of("src", "").unwrap();
        assert!(deps.contains(&"dep1".to_string()) && deps.contains(&"dep2".to_string()));
        assert!(
            deps.contains(&"merged-target".to_string()),
            "merge target is a dependent"
        );
        assert!(
            !deps.contains(&"dep3".to_string()),
            "cross-tenant dependent invisible"
        );
        assert!(!deps.contains(&"src".to_string()), "self excluded");
        // LIKE prefilter false positives (substring) must not leak
        p.put_memory(&mk("decoy", vec!["src-extra-id".into()]))
            .unwrap();
        let deps2 = p.dependents_of("src", "").unwrap();
        assert!(
            !deps2.contains(&"decoy".to_string()),
            "JSON membership verified, not LIKE"
        );
        // tombstoned dependents excluded
        p.tombstone_memory("dep1").unwrap();
        let deps3 = p.dependents_of("src", "").unwrap();
        assert!(!deps3.contains(&"dep1".to_string()));
    }

    // #68 B5: stale_sources round-trips through put/get (full item fidelity).
    #[test]
    fn stale_sources_roundtrip() {
        let p = Persist::open_in_memory().unwrap();
        let mut item = MemoryItem::new_turn_skeleton(
            "m1".into(),
            "ix".into(),
            0,
            "s".into(),
            String::new(),
            MemoryType::Episodic,
            "cites a forgotten source".into(),
            1000,
        );
        p.put_memory(&item).unwrap();
        assert!(p
            .get_memory("m1")
            .unwrap()
            .unwrap()
            .stale_sources
            .is_empty());
        item.stale_sources = vec!["forgotten-1".into(), "forgotten-2".into()];
        p.put_memory(&item).unwrap();
        let got = p.get_memory("m1").unwrap().unwrap();
        assert_eq!(
            got.stale_sources,
            vec!["forgotten-1".to_string(), "forgotten-2".to_string()]
        );
    }

    // M5 #46: v8 加 owner 列; 模拟 v7 旧库 (DROP COLUMN + 回退版本) → migrate 补列。
    #[test]
    fn schema_v8_owner_migration() {
        let p = Persist::open_in_memory().unwrap();
        {
            let c = p.conn().unwrap();
            c.execute_batch("ALTER TABLE memory_item DROP COLUMN owner")
                .unwrap();
            c.execute_batch("PRAGMA user_version=7").unwrap();
            schema::migrate(&c).unwrap();
            assert_eq!(schema::user_version(&c).unwrap(), schema::SCHEMA_VERSION);
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('memory_item') WHERE name='owner'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "v8 owner column restored by migrate");
        }
    }

    // M6 #45 repro: put_memory_with_wop row visible to count() — trust column write path.
    #[test]
    fn wop_put_visible_to_count() {
        let p = Persist::open_in_memory().unwrap();
        let item = MemoryItem::new_turn_skeleton(
            "w1".into(),
            "ix".into(),
            0,
            "s".into(),
            String::new(),
            MemoryType::Episodic,
            "hello rust".into(),
            1000,
        );
        p.put_memory_with_wop(&item, "commit", "{}", 1000).unwrap();
        assert_eq!(p.count().unwrap(), 1, "wop row must be visible");
    }

    // M3 #44: validity roundtrip — 窗口持久化 + 无窗口行 NULL → None (旧行为不变)。
    #[test]
    fn validity_roundtrip_and_null_defaults() {
        let p = Persist::open_in_memory().unwrap();
        let mut a = item_with_content("v1", "rotating credential for lab-router");
        a.valid_from = Some(1_000);
        a.valid_until = Some(2_000);
        p.put_memory(&a).unwrap();
        let got = p.get_memory("v1").unwrap().unwrap();
        assert_eq!(got.valid_from, Some(1_000));
        assert_eq!(got.valid_until, Some(2_000));
        p.put_memory(&item_with_content("v2", "permanent note"))
            .unwrap();
        let got2 = p.get_memory("v2").unwrap().unwrap();
        assert_eq!(got2.valid_from, None, "no window → NULL → None");
        assert_eq!(got2.valid_until, None);
    }

    // issue #92: recorded_at round-trip — 双时态第二轴持久化 + NULL → None (向后兼容)。
    #[test]
    fn recorded_at_roundtrip_and_null_default() {
        let p = Persist::open_in_memory().unwrap();
        let mut a = item_with_content("r1", "fact learned later than it happened");
        a.created_timestamp = 1_000;
        a.recorded_at = Some(5_000);
        p.put_memory(&a).unwrap();
        let got = p.get_memory("r1").unwrap().unwrap();
        assert_eq!(got.created_timestamp, 1_000);
        assert_eq!(got.recorded_at, Some(5_000));

        p.put_memory(&item_with_content("r2", "no recorded_at set"))
            .unwrap();
        let got2 = p.get_memory("r2").unwrap().unwrap();
        assert_eq!(got2.recorded_at, None, "NULL recorded_at → None");
    }

    fn ns_item(id: &str, vec: u64, ns: &str, key: &str) -> MemoryItem {
        let mut m = sample_item(id, &format!("ix-{id}"), 0);
        m.vector_ref = vec.to_string();
        m.namespace = ns.into();
        m.namespace_key = key.into();
        m
    }

    // #21: project 作用域叠 user, 不越界读 local/其他 project/全局。
    #[test]
    fn scoped_vector_lookup_stacks_project_user() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&ns_item("u", 1, "user", "u1")).unwrap();
        p.put_memory(&ns_item("p1", 2, "project", "p1")).unwrap();
        p.put_memory(&ns_item("p2", 3, "project", "p2")).unwrap();
        p.put_memory(&ns_item("l", 4, "local", "m1")).unwrap();
        p.put_memory(&ns_item("g", 5, "", "")).unwrap();
        let all = [1u64, 2, 3, 4, 5];
        let ids = |v: Vec<MemoryItem>| {
            let mut xs: Vec<String> = v.into_iter().map(|m| m.id).collect();
            xs.sort();
            xs
        };
        assert_eq!(
            ids(p
                .get_by_vector_refs_tenant_scoped(&all, "", &NamespaceFilter::new("project", "p1"))
                .unwrap()),
            vec!["p1".to_string(), "u".to_string()]
        );
        assert_eq!(
            ids(p
                .get_by_vector_refs_tenant_scoped(&all, "", &NamespaceFilter::new("local", "m1"))
                .unwrap()),
            vec!["l".to_string()]
        );
        assert_eq!(
            ids(p
                .get_by_vector_refs_tenant_scoped(&all, "", &NamespaceFilter::new("user", ""))
                .unwrap()),
            vec!["u".to_string()]
        );
        assert_eq!(
            p.get_by_vector_refs_tenant_scoped(&all, "", &NamespaceFilter::default())
                .unwrap()
                .len(),
            5
        );
    }

    // #21: 增量变更集与全量列举同语义过滤 (作用域 consolidate 用)。
    #[test]
    fn scoped_list_filters_by_namespace() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&ns_item("u", 1, "user", "u1")).unwrap();
        p.put_memory(&ns_item("p1", 2, "project", "p1")).unwrap();
        p.put_memory(&ns_item("l", 4, "local", "m1")).unwrap();
        let f = NamespaceFilter::new("project", "p1");
        let changed = p.list_changed_since_scoped(0, &f).unwrap();
        assert_eq!(changed.len(), 2, "changed={changed:?}");
        let all = p.list_all_by_tenant_scoped("", &f).unwrap();
        assert_eq!(all.len(), 2);
        assert!(p
            .list_all_by_tenant_scoped("", &NamespaceFilter::new("local", "m1"))
            .unwrap()
            .iter()
            .all(|m| m.namespace == "local"));
    }

    // #21: 未知 namespace fail-closed。
    #[test]
    fn unknown_namespace_rejected() {
        let p = Persist::open_in_memory().unwrap();
        let err = p
            .list_all_by_tenant_scoped("", &NamespaceFilter::new("bogus", "k"))
            .unwrap_err();
        assert!(matches!(err, crate::error::PersistError::Namespace(_)));
    }

    // #64 T2: team 命名空间按 key 隔离 — key=A 写, key=B 读不到, key=A 读到; 不叠 user/project。
    #[test]
    fn team_scoped_isolation() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&ns_item("t-a", 1, "team", "alpha")).unwrap();
        p.put_memory(&ns_item("t-b", 2, "team", "beta")).unwrap();
        p.put_memory(&ns_item("u", 3, "user", "u1")).unwrap();
        p.put_memory(&ns_item("prj", 4, "project", "p1")).unwrap();
        let ids = |f: NamespaceFilter| -> Vec<String> {
            let mut xs: Vec<String> = p
                .list_all_by_tenant_scoped("", &f)
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect();
            xs.sort();
            xs
        };
        assert_eq!(ids(NamespaceFilter::new("team", "alpha")), vec!["t-a"]);
        assert_eq!(ids(NamespaceFilter::new("team", "beta")), vec!["t-b"]);
        // key 空 = tier 内全部 team 行, 不叠 user/project。
        assert_eq!(ids(NamespaceFilter::new("team", "")), vec!["t-a", "t-b"]);
    }

    // #64 T2: list_namespace_keys — distinct keys per tenant+tier, 不泄内容, fail-closed。
    #[test]
    fn list_namespace_keys_per_tier() {
        let p = Persist::open_in_memory().unwrap();
        p.put_memory(&ns_item("t-a", 1, "team", "alpha")).unwrap();
        p.put_memory(&ns_item("t-a2", 2, "team", "alpha")).unwrap();
        p.put_memory(&ns_item("t-b", 3, "team", "beta")).unwrap();
        p.put_memory(&ns_item("u", 4, "user", "u1")).unwrap();
        p.tombstone_memory("t-b").unwrap();
        assert_eq!(
            p.list_namespace_keys("", "team").unwrap(),
            vec!["alpha".to_string()]
        );
        assert_eq!(
            p.list_namespace_keys("", "user").unwrap(),
            vec!["u1".to_string()]
        );
        // 空 tier / 非法 tier fail-closed。
        assert!(p.list_namespace_keys("", "").is_err());
        assert!(p.list_namespace_keys("", "bogus").is_err());
    }

    // §1.10: idx_memory_entity_eid 索引存在 (audit_by_entities 反查依赖)。
    #[test]
    fn schema_has_memory_entity_eid_index() {
        let p = Persist::open_in_memory().unwrap();
        let n: i64 = p
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_memory_entity_eid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    // §1.15: audit_by_entities 走 memory_entity join, 只返回命中 entity 的记忆。
    #[test]
    fn audit_by_entities_join() {
        let p = Persist::open_in_memory().unwrap();
        let mut m1 = sample_item("m-a1", "ix1", 0);
        m1.entities.push(EntityNode::new(
            "ent-a".into(),
            "A".into(),
            EntityType::Tech,
        ));
        let mut m2 = sample_item("m-a2", "ix2", 0);
        m2.entities.push(EntityNode::new(
            "ent-b".into(),
            "B".into(),
            EntityType::Tech,
        ));
        p.put_memory(&m1).unwrap();
        p.put_memory(&m2).unwrap();

        let hit_a = p.audit_by_entities(&["ent-a".into()]).unwrap();
        assert_eq!(hit_a.len(), 1);
        assert_eq!(hit_a[0].id, "m-a1");

        let hit_both = p
            .audit_by_entities(&["ent-a".into(), "ent-b".into()])
            .unwrap();
        assert_eq!(hit_both.len(), 2);

        assert!(p.audit_by_entities(&[]).unwrap().is_empty());
    }

    // §1.15: tombstone 记忆不被 audit 返回 (join 带 m.tombstone=0)。
    #[test]
    fn audit_by_entities_excludes_tombstone() {
        let p = Persist::open_in_memory().unwrap();
        let mut m = sample_item("m-tb", "ix1", 0);
        m.entities.push(EntityNode::new(
            "ent-t".into(),
            "T".into(),
            EntityType::Tech,
        ));
        p.put_memory(&m).unwrap();
        p.tombstone_memory("m-tb").unwrap();
        let hit = p.audit_by_entities(&["ent-t".into()]).unwrap();
        assert!(hit.is_empty(), "tombstone 记忆不应出现在 audit");
    }

    // v1.0.0 B-1: 无 cipher (明文模式) put→get 往返不变 (向后兼容)。
    #[test]
    fn b1_plaintext_roundtrip_no_cipher() {
        let p = Persist::open_in_memory().unwrap();
        let mut m = sample_item("m-plain", "ix", 0);
        m.content = "明文内容".into();
        p.put_memory(&m).unwrap();
        let got = p.get_memory("m-plain").unwrap().unwrap();
        assert_eq!(got.content, "明文内容");
    }

    // v1.0.0 B-1: cipher 注入后, DB 存的是密文 (带 enc:v1: 前缀), 读回解密成明文。
    #[test]
    fn b1_cipher_encrypts_at_rest_and_decrypts_back() {
        use crate::crypto::Cipher;
        let key = [7u8; 32];
        let p = Persist::open_in_memory()
            .unwrap()
            .with_cipher(Some(Cipher::from_raw(key)));
        let mut m = sample_item("m-enc", "ix", 0);
        m.content = "敏感内容".into();
        m.entities.push(EntityNode::new(
            "ent-x".into(),
            "X".into(),
            EntityType::Tech,
        ));
        p.put_memory(&m).unwrap();
        // at-rest: content 列非明文, 带 enc:v1: 前缀。
        let raw_content: String = p
            .conn()
            .unwrap()
            .query_row(
                "SELECT content FROM memory_item WHERE id=?1",
                params!["m-enc"],
                |r| r.get(0),
            )
            .unwrap();
        assert!(raw_content.starts_with("enc:v1:"), "应加密存储, got prefix");
        assert!(!raw_content.contains("敏感"), "明文不得落盘");
        // 读回自动解密。
        let got = p.get_memory("m-enc").unwrap().unwrap();
        assert_eq!(got.content, "敏感内容");
        assert_eq!(got.entities.len(), 1);
        assert_eq!(got.entities[0].name, "X");
    }

    // v1.0.0 B-1: 换 key 读旧密文 → fail-open 返原密文 (服务连续, 非 panic)。
    #[test]
    fn b1_wrong_key_fail_open_returns_raw() {
        use crate::crypto::Cipher;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("enc.db");
        let p = Persist::open(&db)
            .unwrap()
            .with_cipher(Some(Cipher::from_raw([1u8; 32])));
        let mut m = sample_item("m-k", "ix", 0);
        m.content = "secret".into();
        p.put_memory(&m).unwrap();
        drop(p);
        // 不同 key 重开同 DB。
        let p2 = Persist::open(&db)
            .unwrap()
            .with_cipher(Some(Cipher::from_raw([2u8; 32])));
        let got = p2.get_memory("m-k").unwrap().unwrap();
        // fail-open: 不 panic, 返原密文 (非明文 secret)。
        assert!(got.content.starts_with("enc:v1:"), "fail-open 返原密文");
        assert_ne!(got.content, "secret", "错误 key 不得泄露明文");
    }

    // v1.0.0 B-1: 加密 DB 用无 cipher 读 → fail-open 返密文 (旧实例读新库不崩)。
    #[test]
    fn b1_encrypted_read_without_cipher_returns_ciphertext() {
        use crate::crypto::Cipher;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("enc2.db");
        let p = Persist::open(&db)
            .unwrap()
            .with_cipher(Some(Cipher::from_raw([9u8; 32])));
        let mut m = sample_item("m-mix", "ix", 0);
        m.content = "data".into();
        p.put_memory(&m).unwrap();
        drop(p);
        let p2 = Persist::open(&db).unwrap().with_cipher(None);
        let got = p2.get_memory("m-mix").unwrap().unwrap();
        assert!(got.content.starts_with("enc:v1:"));
    }
}
