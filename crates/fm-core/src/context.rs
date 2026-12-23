//! 检索输出 + 检索查询。PRD §5.5, §11.1。

use serde::{Deserialize, Serialize};

use crate::interaction::Turn;
use crate::memory::{MemoryTier, MemoryType};

/// 检索查询参数。PRD §11.1。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrieveQuery {
    pub text: String,
    /// turn 级 top_k（聚合前）。
    pub top_k: usize,
    pub session_id: Option<String>,
    /// #16 多租户: 检索作用域租户。空 = 默认租户 (单租户向后兼容)。
    #[serde(default)]
    pub tenant: String,
    /// issue #21: 检索作用域命名空间 (user/project/local), 空 = 不过滤 (旧行为)。
    #[serde(default)]
    pub namespace: String,
    /// issue #21: 命名空间键。
    #[serde(default)]
    pub namespace_key: String,
    pub tier_filter: Option<Vec<MemoryTier>>,
    /// 压缩目标 token 数（Qwen tokenizer 实算，C4 修正）。
    pub token_budget: usize,
    /// 默认 true: 按 interaction_id 聚合还原完整对话。
    pub aggregate: bool,
    /// #68 B4: 调用方 op class 标签 (净值台账 shutdown 门控)。None = 不参与门控。
    #[serde(default)]
    pub op_class: Option<String>,
    /// FM-2 (survey 2026-12-23): as-of (point-in-time) instant, epoch ms。
    /// Some(t): 检索快照语义 — freshness/validity 窗口按 t 评估, 且只返回
    /// recorded_at (缺省回退 created_timestamp) <= t 的事实。None = 实时行为不变。
    #[serde(default)]
    pub as_of: Option<u64>,
}

impl RetrieveQuery {
    pub fn new(text: impl Into<String>, top_k: usize, token_budget: usize) -> Self {
        Self {
            text: text.into(),
            top_k,
            session_id: None,
            tenant: String::new(),
            namespace: String::new(),
            namespace_key: String::new(),
            tier_filter: None,
            token_budget,
            aggregate: true,
            op_class: None,
            as_of: None,
        }
    }
}

/// 检索输出。注入消费方 prompt。PRD §5.5。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormattedContext {
    pub blocks: Vec<ContextBlock>,
    /// 经 Qwen tokenizer 实算（C4 修正），供消费方截断。
    pub total_tokens: usize,
    /// §2.5: follower 节点陈旧读信号。true = 本节点落后于 leader (分区/同步停滞),
    /// 检索结果可能缺最近 commit。standalone/leader 恒 false。消费方可据此降级或告警,
    /// 不再静默退化为 "越用越懂用户" 的反面 (follower 视图冻结无信号)。
    #[serde(default)]
    pub stale_read: bool,
    /// §2.5: 本节点最近一次成功同步 leader 的时间戳 (ms, 0=从未同步/非 follower)。
    /// 消费方算 staleness 阈值。standalone/leader 恒 0。
    #[serde(default)]
    pub last_sync_at: u64,
}

/// 上下文块（聚合后的 Interaction 视图，含多 Turn）。PRD §5.5。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBlock {
    pub interaction_id: String,
    pub turns: Vec<Turn>,
    pub memory_type: MemoryType,
    pub turns_text: String,
    pub score: f64,
    pub source_entities: Vec<String>,
    /// M5 #46 per-memory ACL: block 级 owner (取自块内首条记忆)。None = 共享。
    /// 检索边界 (fm-server) 按调用方过滤; serde default 保旧 JSON 兼容。
    #[serde(default)]
    pub owner: Option<String>,
    /// HARN-001: versioned interaction-level metadata projection (quarantined/
    /// origin/scan_rules written by the harness at commit). None = row committed
    /// before this projection, or peer without the field. serde default keeps
    /// old JSON compatible in both directions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// FM-4 (survey 2026-12-23): fused signal components of the block's
    /// best-scoring turn (cosine / bm25 / graph_affinity / freshness /
    /// validity) — why this block ranked here. None on legacy wire shapes
    /// (skip_serializing_if), absent only for blocks built outside retrieval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_breakdown: Option<SignalBreakdown>,
}

/// Per-retrieval signal components (FM-4). Plain data — lives here so
/// ContextBlock stays wire-serializable without an fm-engine dependency.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SignalBreakdown {
    pub cosine: f64,
    pub bm25: f64,
    pub graph_affinity: f64,
    pub freshness: f64,
    pub validity: f64,
    /// FM-3 (survey 2026-12-23): Jaccard overlap of query vs candidate entity
    /// ids. Shipped at W_E=0 — ablatable, not load-bearing.
    #[serde(default)]
    pub entity_overlap: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_defaults() {
        let q = RetrieveQuery::new("hi", 10, 2048);
        assert_eq!(q.top_k, 10);
        assert!(q.aggregate);
        assert!(q.session_id.is_none());
    }
}
