//! 市场目录的持久化：数据源、市场快照、匹配对（迁移 v2）。
//!
//! 约定：
//! - 同步**不删除**市场行：不在最新快照里的置 `active = 0`，所以匹配对不会悬空；
//! - 匹配对引用市场用 `ON DELETE RESTRICT`——数据源下的市场还被引用时，删数据源会被拒绝；
//! - 价格 / 统计类字段只是最近一次同步的快照，用来展示与估算价差，不是实时行情。

use crate::{Result, Store, StoreError};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;
use std::collections::HashMap;

pub(crate) const SCHEMA_V2: &str = "
CREATE TABLE market_sources (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  exchange        TEXT NOT NULL CHECK (exchange IN ('hyperliquid','lighter')),
  network         TEXT NOT NULL,
  rest_url        TEXT NOT NULL,
  dex             TEXT NOT NULL DEFAULT '',
  label           TEXT NOT NULL,
  enabled         INTEGER NOT NULL DEFAULT 1,
  origin          TEXT NOT NULL CHECK (origin IN ('account','manual')),
  last_sync_at    INTEGER,
  last_sync_ok    INTEGER,
  last_sync_error TEXT,
  market_count    INTEGER NOT NULL DEFAULT 0,
  created_at      INTEGER NOT NULL,
  UNIQUE (exchange, rest_url, dex)
);
CREATE TABLE markets (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  source_id      INTEGER NOT NULL REFERENCES market_sources(id) ON DELETE CASCADE,
  ext_id         TEXT NOT NULL,
  symbol         TEXT NOT NULL,
  base           TEXT NOT NULL,
  kind           TEXT NOT NULL DEFAULT 'perp',
  status         TEXT NOT NULL,
  active         INTEGER NOT NULL DEFAULT 1,
  size_decimals  INTEGER NOT NULL DEFAULT 0,
  price_decimals INTEGER,
  min_base       REAL,
  min_quote      REAL,
  max_leverage   REAL,
  mark_px        REAL,
  index_px       REAL,
  funding_bp_h   REAL,
  open_interest  REAL,
  day_ntl_vlm    REAL,
  extra_json     TEXT NOT NULL DEFAULT '{}',
  first_seen     INTEGER NOT NULL,
  last_seen      INTEGER NOT NULL,
  updated_at     INTEGER NOT NULL,
  UNIQUE (source_id, ext_id)
);
CREATE INDEX idx_markets_source ON markets(source_id, active);
CREATE INDEX idx_markets_base ON markets(base);
CREATE TABLE market_pairs (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  symbol        TEXT NOT NULL,
  hl_market_id  INTEGER NOT NULL REFERENCES markets(id) ON DELETE RESTRICT,
  lt_market_id  INTEGER NOT NULL REFERENCES markets(id) ON DELETE RESTRICT,
  state         TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','paused','blacklisted')),
  note          TEXT NOT NULL DEFAULT '',
  dev_bp        REAL,
  dev_basis     TEXT,
  dev_at        INTEGER,
  dev_confirmed INTEGER NOT NULL DEFAULT 0,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  UNIQUE (hl_market_id, lt_market_id)
);
CREATE INDEX idx_pairs_lt ON market_pairs(lt_market_id);
";

/// 迁移 v11：解除 `accounts` / `market_sources` 的双所 CHECK 约束，并将 `market_pairs` 泛化为 `leg_a_market_id` / `leg_b_market_id`。
pub(crate) const SCHEMA_V11: &str = "
CREATE TABLE accounts_new (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  exchange        TEXT NOT NULL CHECK (length(exchange) > 0),
  label           TEXT NOT NULL UNIQUE,
  network         TEXT NOT NULL,
  rest_url        TEXT,
  enabled         INTEGER NOT NULL DEFAULT 1,
  notes           TEXT NOT NULL DEFAULT '',
  params_json     TEXT NOT NULL,
  last_check_at   INTEGER,
  last_check_ok   INTEGER,
  last_check_json TEXT,
  created_at      INTEGER NOT NULL,
  updated_at      INTEGER NOT NULL
);
INSERT INTO accounts_new SELECT id, exchange, label, network, rest_url, enabled, notes, params_json, last_check_at, last_check_ok, last_check_json, created_at, updated_at FROM accounts;
DROP TABLE accounts;
ALTER TABLE accounts_new RENAME TO accounts;

CREATE TABLE market_sources_new (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  exchange        TEXT NOT NULL CHECK (length(exchange) > 0),
  network         TEXT NOT NULL,
  rest_url        TEXT NOT NULL,
  dex             TEXT NOT NULL DEFAULT '',
  label           TEXT NOT NULL,
  enabled         INTEGER NOT NULL DEFAULT 1,
  origin          TEXT NOT NULL CHECK (origin IN ('account','manual')),
  last_sync_at    INTEGER,
  last_sync_ok    INTEGER,
  last_sync_error TEXT,
  market_count    INTEGER NOT NULL DEFAULT 0,
  created_at      INTEGER NOT NULL,
  UNIQUE (exchange, rest_url, dex)
);
INSERT INTO market_sources_new SELECT id, exchange, network, rest_url, dex, label, enabled, origin, last_sync_at, last_sync_ok, last_sync_error, market_count, created_at FROM market_sources;
DROP TABLE market_sources;
ALTER TABLE market_sources_new RENAME TO market_sources;

CREATE TABLE market_pairs_new (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  symbol          TEXT NOT NULL,
  leg_a_market_id INTEGER NOT NULL REFERENCES markets(id) ON DELETE RESTRICT,
  leg_b_market_id INTEGER NOT NULL REFERENCES markets(id) ON DELETE RESTRICT,
  state           TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','paused','blacklisted')),
  note            TEXT NOT NULL DEFAULT '',
  dev_bp          REAL,
  dev_basis       TEXT,
  dev_at          INTEGER,
  dev_confirmed   INTEGER NOT NULL DEFAULT 0,
  created_at      INTEGER NOT NULL,
  updated_at      INTEGER NOT NULL,
  UNIQUE (leg_a_market_id, leg_b_market_id)
);
INSERT INTO market_pairs_new SELECT id, symbol, hl_market_id, lt_market_id, state, note, dev_bp, dev_basis, dev_at, dev_confirmed, created_at, updated_at FROM market_pairs;
DROP TABLE market_pairs;
ALTER TABLE market_pairs_new RENAME TO market_pairs;
CREATE INDEX idx_pairs_leg_b ON market_pairs(leg_b_market_id);
";

// ---------------------------------------------------------------- 数据源

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SourceRow {
    pub id: i64,
    pub exchange: String,
    pub network: String,
    pub rest_url: String,
    /// Hyperliquid 的 dex；主 dex 与 Lighter 为空字符串
    pub dex: String,
    pub label: String,
    pub enabled: bool,
    /// `account`（由账户派生）或 `manual`（手动追加）
    pub origin: String,
    pub last_sync_at: Option<i64>,
    pub last_sync_ok: Option<bool>,
    pub last_sync_error: Option<String>,
    /// 可交易的市场数（最近一次同步里还在，且交易所没有标记下架 / 冻结）
    pub market_count: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewSource {
    pub exchange: String,
    pub network: String,
    pub rest_url: String,
    pub dex: String,
    pub label: String,
    pub origin: String,
}

const SOURCE_COLS: &str = "id, exchange, network, rest_url, dex, label, enabled, origin, last_sync_at, last_sync_ok, last_sync_error, market_count, created_at";

fn source_of(r: &Row<'_>) -> rusqlite::Result<SourceRow> {
    Ok(SourceRow {
        id: r.get(0)?,
        exchange: r.get(1)?,
        network: r.get(2)?,
        rest_url: r.get(3)?,
        dex: r.get(4)?,
        label: r.get(5)?,
        enabled: r.get::<_, i64>(6)? != 0,
        origin: r.get(7)?,
        last_sync_at: r.get(8)?,
        last_sync_ok: r.get::<_, Option<i64>>(9)?.map(|v| v != 0),
        last_sync_error: r.get(10)?,
        market_count: r.get(11)?,
        created_at: r.get(12)?,
    })
}

// ---------------------------------------------------------------- 市场

/// 同步抓回来的一个市场（统一格式）
#[derive(Debug, Clone, PartialEq)]
pub struct NewMarket {
    /// 交易所内的唯一标识：HL 是币名（`io:NVDA`），Lighter 是 market_id 的十进制文本
    pub ext_id: String,
    pub symbol: String,
    /// 归一化后的标的名，用来生成匹配建议
    pub base: String,
    /// `active` / `delisted` / `frozen`
    pub status: String,
    pub size_decimals: u32,
    pub price_decimals: Option<u32>,
    pub min_base: Option<f64>,
    pub min_quote: Option<f64>,
    pub max_leverage: Option<f64>,
    pub mark_px: Option<f64>,
    pub index_px: Option<f64>,
    pub funding_bp_h: Option<f64>,
    pub open_interest: Option<f64>,
    pub day_ntl_vlm: Option<f64>,
    /// 交易所专属的附加信息（HL 的 asset_id / margin_mode / growth_mode，Lighter 的费率等）
    pub extra_json: String,
}

/// 一个市场 + 它所属数据源的摘要 + 被匹配的次数
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MarketView {
    pub id: i64,
    pub source_id: i64,
    pub ext_id: String,
    pub symbol: String,
    pub base: String,
    pub kind: String,
    pub status: String,
    /// 最近一次同步里还在不在
    pub active: bool,
    pub size_decimals: u32,
    pub price_decimals: Option<u32>,
    pub min_base: Option<f64>,
    pub min_quote: Option<f64>,
    pub max_leverage: Option<f64>,
    pub mark_px: Option<f64>,
    pub index_px: Option<f64>,
    pub funding_bp_h: Option<f64>,
    pub open_interest: Option<f64>,
    pub day_ntl_vlm: Option<f64>,
    /// 接口里改为输出解析后的 `extra`，不重复输出原始文本
    #[serde(skip_serializing)]
    pub extra_json: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub updated_at: i64,
    pub exchange: String,
    pub network: String,
    pub dex: String,
    pub source_label: String,
    pub source_enabled: bool,
    pub source_last_sync_at: Option<i64>,
    pub pair_count: i64,
    /// 数据源的 REST 地址（实时取中间价时用）
    pub rest_url: String,
}

impl MarketView {
    /// 能不能拿来交易：最近一次同步里还在，并且交易所没有标记下架 / 冻结
    pub fn tradable(&self) -> bool {
        self.active && self.status == "active"
    }
}

const MARKET_SELECT: &str = "SELECT m.id, m.source_id, m.ext_id, m.symbol, m.base, m.kind, m.status, m.active, m.size_decimals, m.price_decimals, m.min_base, m.min_quote, m.max_leverage,
       m.mark_px, m.index_px, m.funding_bp_h, m.open_interest, m.day_ntl_vlm, m.extra_json, m.first_seen, m.last_seen, m.updated_at,
       s.exchange, s.network, s.dex, s.label, s.enabled, s.last_sync_at,
       (SELECT COUNT(*) FROM market_pairs p WHERE p.leg_a_market_id = m.id OR p.leg_b_market_id = m.id), s.rest_url
  FROM markets m JOIN market_sources s ON s.id = m.source_id";

fn market_of(r: &Row<'_>) -> rusqlite::Result<MarketView> {
    Ok(MarketView {
        id: r.get(0)?,
        source_id: r.get(1)?,
        ext_id: r.get(2)?,
        symbol: r.get(3)?,
        base: r.get(4)?,
        kind: r.get(5)?,
        status: r.get(6)?,
        active: r.get::<_, i64>(7)? != 0,
        size_decimals: r.get::<_, i64>(8)? as u32,
        price_decimals: r.get::<_, Option<i64>>(9)?.map(|v| v as u32),
        min_base: r.get(10)?,
        min_quote: r.get(11)?,
        max_leverage: r.get(12)?,
        mark_px: r.get(13)?,
        index_px: r.get(14)?,
        funding_bp_h: r.get(15)?,
        open_interest: r.get(16)?,
        day_ntl_vlm: r.get(17)?,
        extra_json: r.get(18)?,
        first_seen: r.get(19)?,
        last_seen: r.get(20)?,
        updated_at: r.get(21)?,
        exchange: r.get(22)?,
        network: r.get(23)?,
        dex: r.get(24)?,
        source_label: r.get(25)?,
        source_enabled: r.get::<_, i64>(26)? != 0,
        source_last_sync_at: r.get(27)?,
        pair_count: r.get(28)?,
        rest_url: r.get(29)?,
    })
}

/// 一次同步相对上一次的差异（列表只保留前 20 个名字，足够写审计）
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SyncDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub total: usize,
}

impl SyncDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
    pub fn summary(&self) -> String {
        format!("共 {} 个 · 新增 {} · 消失 {} · 变更 {}", self.total, self.added.len(), self.removed.len(), self.changed.len())
    }
}

#[derive(Debug, Clone, Default)]
pub struct MarketFilter {
    pub source_ids: Vec<i64>,
    pub exchange: Option<String>,
    /// 子串匹配（不区分大小写）：symbol 或归一化后的标的名
    pub q: Option<String>,
    /// `tradable`（可交易）/ `inactive`（已下架 / 消失 / 冻结）；`None` 表示全部
    pub status: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

// ---------------------------------------------------------------- 匹配对

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairRow {
    pub id: i64,
    pub symbol: String,
    pub hl_market_id: i64,
    pub lt_market_id: i64,
    /// `active`（启用）/ `paused`（暂缓）/ `blacklisted`（黑名单）
    pub state: String,
    pub note: String,
    pub dev_bp: Option<f64>,
    /// 偏差用的是实时中间价（`mid`）还是最近一次同步的标记价（`mark`）
    pub dev_basis: Option<String>,
    pub dev_at: Option<i64>,
    /// 偏差超阈值时，用户是否二次确认过
    pub dev_confirmed: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewPair {
    pub symbol: String,
    pub hl_market_id: i64,
    pub lt_market_id: i64,
    pub state: String,
    pub note: String,
    pub dev_bp: Option<f64>,
    pub dev_basis: Option<String>,
    pub dev_at: Option<i64>,
    pub dev_confirmed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PairPatch {
    pub symbol: Option<String>,
    pub note: Option<String>,
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairView {
    #[serde(flatten)]
    pub pair: PairRow,
    pub hl: MarketView,
    pub lt: MarketView,
}

const PAIR_COLS: &str = "id, symbol, leg_a_market_id, leg_b_market_id, state, note, dev_bp, dev_basis, dev_at, dev_confirmed, created_at, updated_at";

fn pair_of(r: &Row<'_>) -> rusqlite::Result<PairRow> {
    Ok(PairRow {
        id: r.get(0)?,
        symbol: r.get(1)?,
        hl_market_id: r.get(2)?,
        lt_market_id: r.get(3)?,
        state: r.get(4)?,
        note: r.get(5)?,
        dev_bp: r.get(6)?,
        dev_basis: r.get(7)?,
        dev_at: r.get(8)?,
        dev_confirmed: r.get::<_, i64>(9)? != 0,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

/// 外键冲突。级联删除时 SQLite 用触发器实现 RESTRICT，扩展码是 TRIGGER（1811）而不是 FOREIGNKEY（787），
/// 所以同时看错误文本。
pub(crate) fn is_fk(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, msg)
        if f.code == rusqlite::ErrorCode::ConstraintViolation
            && (f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY || msg.as_deref().is_some_and(|m| m.contains("FOREIGN KEY"))))
}

fn is_unique(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation && (f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE || f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY))
}

impl Store {
    // ------------------------------------------------------------ 数据源

    /// 按 (交易所, REST 地址, dex) 去重：已存在就原样返回，不改它的启用状态与来源。返回 `(id, 是否新建)`。
    pub fn upsert_source(&self, s: &NewSource, now_ms: i64) -> Result<(i64, bool)> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO market_sources(exchange, network, rest_url, dex, label, origin, created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![s.exchange, s.network, s.rest_url, s.dex, s.label, s.origin, now_ms],
        )?;
        let id: i64 = self.conn.query_row("SELECT id FROM market_sources WHERE exchange=?1 AND rest_url=?2 AND dex=?3", params![s.exchange, s.rest_url, s.dex], |r| r.get(0))?;
        Ok((id, n > 0))
    }

    pub fn list_sources(&self) -> Result<Vec<SourceRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {SOURCE_COLS} FROM market_sources ORDER BY exchange DESC, dex, id"))?;
        let rows = st.query_map([], source_of)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_source(&self, id: i64) -> Result<Option<SourceRow>> {
        Ok(self.conn.query_row(&format!("SELECT {SOURCE_COLS} FROM market_sources WHERE id=?1"), params![id], source_of).optional()?)
    }

    pub fn set_source_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        if self.conn.execute("UPDATE market_sources SET enabled=?2 WHERE id=?1", params![id, enabled as i64])? == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 删数据源（其下的市场一并删除）。市场还被匹配对引用时拒绝。
    pub fn delete_source(&self, id: i64) -> Result<bool> {
        match self.conn.execute("DELETE FROM market_sources WHERE id=?1", params![id]) {
            Ok(n) => Ok(n > 0),
            Err(e) if is_fk(&e) => Err(StoreError::InUse("这个数据源下的市场还在匹配对里，请先解除匹配".into())),
            Err(e) => Err(e.into()),
        }
    }

    /// 记录一次同步失败（成功由 `replace_markets` 一并写入）
    pub fn record_sync_failure(&self, id: i64, at_ms: i64, error: &str) -> Result<()> {
        self.conn.execute("UPDATE market_sources SET last_sync_at=?2, last_sync_ok=0, last_sync_error=?3 WHERE id=?1", params![id, at_ms, error])?;
        Ok(())
    }

    // ------------------------------------------------------------ 市场

    /// 用最新快照替换一个数据源的市场（一个事务）：新增 / 更新 / 把消失的置为 `active = 0`，并写入同步结果。
    pub fn replace_markets(&mut self, source_id: i64, markets: &[NewMarket], now_ms: i64) -> Result<SyncDiff> {
        let tx = self.conn.transaction()?;
        let exists: bool = tx.query_row("SELECT 1 FROM market_sources WHERE id=?1", params![source_id], |_| Ok(true)).optional()?.unwrap_or(false);
        if !exists {
            return Err(StoreError::NotFound);
        }
        // 已有的市场：ext_id → (id, active, status, size_decimals, price_decimals, min_base, min_quote, max_leverage)
        type Old = (i64, bool, String, i64, Option<i64>, Option<f64>, Option<f64>, Option<f64>);
        let mut old: HashMap<String, Old> = HashMap::new();
        {
            let mut st = tx.prepare("SELECT ext_id, id, active, status, size_decimals, price_decimals, min_base, min_quote, max_leverage FROM markets WHERE source_id=?1")?;
            let rows = st.query_map(params![source_id], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))))?;
            for row in rows {
                let (k, v) = row?;
                old.insert(k, v);
            }
        }
        let mut diff = SyncDiff { total: markets.len(), ..Default::default() };
        let push = |v: &mut Vec<String>, s: &str| {
            if v.len() < 20 {
                v.push(s.to_string());
            }
        };
        let mut seen = std::collections::HashSet::new();
        for m in markets {
            if !seen.insert(m.ext_id.clone()) {
                continue; // 同一份快照里重复的条目只取第一个
            }
            match old.get(&m.ext_id) {
                Some((id, was_active, status, sd, pd, mb, mq, ml)) => {
                    if !*was_active {
                        push(&mut diff.added, &m.symbol);
                    } else if *status != m.status || *sd != m.size_decimals as i64 || *pd != m.price_decimals.map(|v| v as i64) || *mb != m.min_base || *mq != m.min_quote || *ml != m.max_leverage {
                        push(&mut diff.changed, &m.symbol);
                    }
                    tx.execute(
                        "UPDATE markets SET symbol=?2, base=?3, status=?4, active=1, size_decimals=?5, price_decimals=?6, min_base=?7, min_quote=?8, max_leverage=?9,
                                mark_px=?10, index_px=?11, funding_bp_h=?12, open_interest=?13, day_ntl_vlm=?14, extra_json=?15, last_seen=?16, updated_at=?16 WHERE id=?1",
                        params![id, m.symbol, m.base, m.status, m.size_decimals, m.price_decimals, m.min_base, m.min_quote, m.max_leverage, m.mark_px, m.index_px, m.funding_bp_h, m.open_interest, m.day_ntl_vlm, m.extra_json, now_ms],
                    )?;
                }
                None => {
                    push(&mut diff.added, &m.symbol);
                    tx.execute(
                        "INSERT INTO markets(source_id, ext_id, symbol, base, status, size_decimals, price_decimals, min_base, min_quote, max_leverage,
                                mark_px, index_px, funding_bp_h, open_interest, day_ntl_vlm, extra_json, first_seen, last_seen, updated_at)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?17,?17)",
                        params![source_id, m.ext_id, m.symbol, m.base, m.status, m.size_decimals, m.price_decimals, m.min_base, m.min_quote, m.max_leverage, m.mark_px, m.index_px, m.funding_bp_h, m.open_interest, m.day_ntl_vlm, m.extra_json, now_ms],
                    )?;
                }
            }
        }
        for (ext_id, (id, was_active, ..)) in &old {
            if *was_active && !seen.contains(ext_id) {
                let symbol: String = tx.query_row("SELECT symbol FROM markets WHERE id=?1", params![id], |r| r.get(0))?;
                push(&mut diff.removed, &symbol);
                tx.execute("UPDATE markets SET active=0, updated_at=?2 WHERE id=?1", params![id, now_ms])?;
            }
        }
        diff.added.sort();
        diff.removed.sort();
        diff.changed.sort();
        let active: i64 = tx.query_row("SELECT COUNT(*) FROM markets WHERE source_id=?1 AND active=1 AND status='active'", params![source_id], |r| r.get(0))?;
        tx.execute("UPDATE market_sources SET last_sync_at=?2, last_sync_ok=1, last_sync_error=NULL, market_count=?3 WHERE id=?1", params![source_id, now_ms, active])?;
        tx.commit()?;
        Ok(diff)
    }

    pub fn get_market(&self, id: i64) -> Result<Option<MarketView>> {
        Ok(self.conn.query_row(&format!("{MARKET_SELECT} WHERE m.id=?1"), params![id], market_of).optional()?)
    }

    /// 这些数据源下**全部**市场（含已消失的），生成建议时用
    pub fn markets_of_sources(&self, source_ids: &[i64]) -> Result<Vec<MarketView>> {
        if source_ids.is_empty() {
            return Ok(vec![]);
        }
        let ph = vec!["?"; source_ids.len()].join(",");
        let mut st = self.conn.prepare(&format!("{MARKET_SELECT} WHERE m.source_id IN ({ph}) ORDER BY m.symbol"))?;
        let rows = st.query_map(rusqlite::params_from_iter(source_ids.iter()), market_of)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 浏览市场：返回 `(符合条件的总数, 当前页)`
    pub fn list_markets(&self, f: &MarketFilter) -> Result<(i64, Vec<MarketView>)> {
        let mut conds: Vec<String> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if !f.source_ids.is_empty() {
            conds.push(format!("m.source_id IN ({})", vec!["?"; f.source_ids.len()].join(",")));
            vals.extend(f.source_ids.iter().map(|i| (*i).into()));
        }
        if let Some(e) = &f.exchange {
            conds.push("s.exchange = ?".into());
            vals.push(e.clone().into());
        }
        if let Some(q) = f.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            conds.push("(m.symbol LIKE ? ESCAPE '\\' OR m.base LIKE ? ESCAPE '\\')".into());
            let like = format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
            vals.push(like.clone().into());
            vals.push(like.into());
        }
        match f.status.as_deref() {
            Some("tradable") => conds.push("m.active = 1 AND m.status = 'active'".into()),
            Some("inactive") => conds.push("(m.active = 0 OR m.status <> 'active')".into()),
            _ => {}
        }
        let wh = if conds.is_empty() { String::new() } else { format!(" WHERE {}", conds.join(" AND ")) };
        let total: i64 = self.conn.query_row(&format!("SELECT COUNT(*) FROM markets m JOIN market_sources s ON s.id = m.source_id{wh}"), rusqlite::params_from_iter(vals.iter()), |r| r.get(0))?;
        let mut page_vals = vals.clone();
        page_vals.push((f.limit.clamp(1, 500) as i64).into());
        page_vals.push((f.offset as i64).into());
        let mut st = self.conn.prepare(&format!("{MARKET_SELECT}{wh} ORDER BY m.active DESC, m.symbol COLLATE NOCASE, m.id LIMIT ? OFFSET ?"))?;
        let rows = st.query_map(rusqlite::params_from_iter(page_vals.iter()), market_of)?;
        Ok((total, rows.collect::<rusqlite::Result<Vec<_>>>()?))
    }

    // ------------------------------------------------------------ 匹配对

    pub fn create_pair(&self, p: &NewPair, now_ms: i64) -> Result<i64> {
        let r = self.conn.execute(
            "INSERT INTO market_pairs(symbol, leg_a_market_id, leg_b_market_id, state, note, dev_bp, dev_basis, dev_at, dev_confirmed, created_at, updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)",
            params![p.symbol, p.hl_market_id, p.lt_market_id, p.state, p.note, p.dev_bp, p.dev_basis, p.dev_at, p.dev_confirmed as i64, now_ms],
        );
        match r {
            Ok(_) => Ok(self.conn.last_insert_rowid()),
            Err(e) if is_unique(&e) => Err(StoreError::PairExists),
            Err(e) if is_fk(&e) => Err(StoreError::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    fn pair_view(&self, row: PairRow) -> Result<PairView> {
        let hl = self.get_market(row.hl_market_id)?.ok_or_else(|| StoreError::Data("匹配对引用的 HL 市场不存在".into()))?;
        let lt = self.get_market(row.lt_market_id)?.ok_or_else(|| StoreError::Data("匹配对引用的 Lighter 市场不存在".into()))?;
        Ok(PairView { pair: row, hl, lt })
    }

    pub fn get_pair(&self, id: i64) -> Result<Option<PairView>> {
        let row = self.conn.query_row(&format!("SELECT {PAIR_COLS} FROM market_pairs WHERE id=?1"), params![id], pair_of).optional()?;
        row.map(|r| self.pair_view(r)).transpose()
    }

    pub fn list_pairs(&self) -> Result<Vec<PairView>> {
        let rows: Vec<PairRow> = {
            let mut st = self.conn.prepare(&format!("SELECT {PAIR_COLS} FROM market_pairs ORDER BY symbol COLLATE NOCASE, id"))?;
            let it = st.query_map([], pair_of)?;
            it.collect::<rusqlite::Result<Vec<_>>>()?
        };
        rows.into_iter().map(|r| self.pair_view(r)).collect()
    }

    pub fn update_pair(&self, id: i64, patch: &PairPatch, now_ms: i64) -> Result<()> {
        let mut sets: Vec<&str> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(v) = &patch.symbol {
            sets.push("symbol=?");
            vals.push(v.clone().into());
        }
        if let Some(v) = &patch.note {
            sets.push("note=?");
            vals.push(v.clone().into());
        }
        if let Some(v) = &patch.state {
            sets.push("state=?");
            vals.push(v.clone().into());
        }
        sets.push("updated_at=?");
        vals.push(now_ms.into());
        vals.push(id.into());
        let n = self.conn.execute(&format!("UPDATE market_pairs SET {} WHERE id=?", sets.join(", ")), rusqlite::params_from_iter(vals.iter()))?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 重新校验后更新偏差记录。`confirmed = None` 表示不改"是否确认过"。
    pub fn set_pair_deviation(&self, id: i64, dev_bp: f64, basis: &str, at_ms: i64, confirmed: Option<bool>) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE market_pairs SET dev_bp=?2, dev_basis=?3, dev_at=?4, dev_confirmed=COALESCE(?5, dev_confirmed), updated_at=?4 WHERE id=?1",
            params![id, dev_bp, basis, at_ms, confirmed.map(|c| c as i64)],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub fn delete_pair(&self, id: i64) -> Result<bool> {
        match self.conn.execute("DELETE FROM market_pairs WHERE id=?1", params![id]) {
            Ok(n) => Ok(n > 0),
            // 被策略模板观察着（`strategy_watch` 的外键是 RESTRICT）：告诉人是谁在用
            Err(e) if is_fk(&e) => {
                let watchers = self.strategies_watching(id).unwrap_or_default();
                let bots = self.bots_using_pair(id).unwrap_or_default();
                let mut why = Vec::new();
                if !bots.is_empty() {
                    why.push(format!("Bot「{}」在用它，先从 Bot 里移除", bots.join("」「")));
                }
                if !watchers.is_empty() {
                    why.push(format!("策略模板「{}」在观察它，先在策略管理里取消观察", watchers.join("」「")));
                }
                Err(StoreError::InUse(if why.is_empty() { "这个匹配对还被别的数据引用，不能解除".into() } else { format!("这个匹配对不能解除：{}", why.join("；")) }))
            }
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn src(ex: &str, dex: &str) -> NewSource {
        NewSource {
            exchange: ex.into(),
            network: if ex == "hyperliquid" { "mainnet".into() } else { "robinhood".into() },
            rest_url: if ex == "hyperliquid" { "https://api.hyperliquid.xyz".into() } else { "https://api.rh.lighter.xyz".into() },
            dex: dex.into(),
            label: format!("{ex}/{dex}"),
            origin: "account".into(),
        }
    }

    fn mk(ext: &str, symbol: &str, base: &str) -> NewMarket {
        NewMarket {
            ext_id: ext.into(),
            symbol: symbol.into(),
            base: base.into(),
            status: "active".into(),
            size_decimals: 3,
            price_decimals: None,
            min_base: None,
            min_quote: None,
            max_leverage: Some(20.0),
            mark_px: Some(100.0),
            index_px: None,
            funding_bp_h: Some(0.5),
            open_interest: Some(10.0),
            day_ntl_vlm: Some(1000.0),
            extra_json: "{}".into(),
        }
    }

    fn pair(hl: i64, lt: i64) -> NewPair {
        NewPair { symbol: "NVDA".into(), hl_market_id: hl, lt_market_id: lt, state: "active".into(), note: String::new(), dev_bp: Some(-10.0), dev_basis: Some("mid".into()), dev_at: Some(5), dev_confirmed: false }
    }

    /// 一个 HL(io) 数据源 + 一个 Lighter 数据源，各有两个市场
    fn setup() -> (Store, i64, i64) {
        let mut s = Store::open_memory().unwrap();
        let (hl, _) = s.upsert_source(&src("hyperliquid", "io"), 1).unwrap();
        let (lt, _) = s.upsert_source(&src("lighter", ""), 1).unwrap();
        s.replace_markets(hl, &[mk("io:NVDA", "io:NVDA", "NVDA"), mk("io:AAPL", "io:AAPL", "AAPL")], 10).unwrap();
        s.replace_markets(lt, &[mk("15", "NVDA", "NVDA"), mk("10", "AAPL", "AAPL")], 10).unwrap();
        (s, hl, lt)
    }

    fn find(s: &Store, source: i64, ext: &str) -> MarketView {
        s.markets_of_sources(&[source]).unwrap().into_iter().find(|m| m.ext_id == ext).unwrap()
    }

    #[test]
    fn migration_v2_keeps_v1_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            // 造一个只有 v1 表结构的旧库，里面有一个账户
            let c = Connection::open(&path).unwrap();
            c.execute_batch(crate::SCHEMA_V1).unwrap();
            c.pragma_update(None, "user_version", 1i64).unwrap();
            c.execute("INSERT INTO accounts(exchange,label,network,params_json,created_at,updated_at) VALUES('lighter','old','robinhood','{}',1,1)", []).unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.list_accounts().unwrap()[0].label, "old", "旧数据不能丢");
        assert!(s.list_sources().unwrap().is_empty());
        let v: i64 = s.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        // v1 的旧库一路迁移到当前最新版本（v2 市场目录、v3 策略），不是停在 v2
        assert_eq!(v as usize, crate::MIGRATIONS.len());
        assert!(s.list_strategies(true).unwrap().is_empty());
    }

    #[test]
    fn sources_are_unique_by_exchange_rest_and_dex() {
        let s = Store::open_memory().unwrap();
        let (a, created) = s.upsert_source(&src("hyperliquid", "io"), 1).unwrap();
        assert!(created);
        let (b, created2) = s.upsert_source(&src("hyperliquid", "io"), 2).unwrap();
        assert_eq!((a, created2), (b, false), "重复追加返回已有的");
        let (c, _) = s.upsert_source(&src("hyperliquid", ""), 3).unwrap();
        assert_ne!(a, c, "主 dex 与 io 是两个数据源");
        s.set_source_enabled(a, false).unwrap();
        assert!(!s.get_source(a).unwrap().unwrap().enabled);
        s.upsert_source(&src("hyperliquid", "io"), 4).unwrap();
        assert!(!s.get_source(a).unwrap().unwrap().enabled, "再次 upsert 不会把用户停用的数据源重新启用");
        assert!(matches!(s.set_source_enabled(999, true), Err(StoreError::NotFound)));
    }

    #[test]
    fn sync_diff_marks_added_removed_changed_and_keeps_removed_rows() {
        let (mut s, hl, _) = setup();
        let src_row = s.get_source(hl).unwrap().unwrap();
        assert_eq!((src_row.market_count, src_row.last_sync_ok, src_row.last_sync_at), (2, Some(true), Some(10)));
        let nvda_id = find(&s, hl, "io:NVDA").id;

        // 第二次：NVDA 精度变了、AAPL 消失、新增 SNDK、NVDA 被标记 delisted
        let mut nvda = mk("io:NVDA", "io:NVDA", "NVDA");
        nvda.size_decimals = 4;
        nvda.status = "delisted".into();
        let d = s.replace_markets(hl, &[nvda, mk("io:SNDK", "io:SNDK", "SNDK")], 20).unwrap();
        assert_eq!((d.added.clone(), d.removed.clone(), d.changed.clone(), d.total), (vec!["io:SNDK".to_string()], vec!["io:AAPL".to_string()], vec!["io:NVDA".to_string()], 2));
        assert!(!d.is_empty());

        let aapl = find(&s, hl, "io:AAPL");
        assert!(!aapl.active && !aapl.tradable(), "消失的市场保留，只是 active=0");
        assert_eq!(aapl.last_seen, 10);
        let nvda = find(&s, hl, "io:NVDA");
        assert_eq!((nvda.id, nvda.size_decimals, nvda.status.as_str(), nvda.first_seen, nvda.last_seen), (nvda_id, 4, "delisted", 10, 20));
        assert!(nvda.active && !nvda.tradable(), "交易所标记下架：还在列表里但不可交易");
        assert_eq!(s.get_source(hl).unwrap().unwrap().market_count, 1, "market_count 只数可交易的：NVDA 已下架、AAPL 已消失，只剩 SNDK");

        // 第三次：AAPL 回来了 → 算新增，id 不变
        let aapl_id = aapl.id;
        let d = s.replace_markets(hl, &[mk("io:AAPL", "io:AAPL", "AAPL"), mk("io:NVDA", "io:NVDA", "NVDA"), mk("io:SNDK", "io:SNDK", "SNDK")], 30).unwrap();
        assert_eq!(d.added, vec!["io:AAPL".to_string()]);
        assert_eq!(find(&s, hl, "io:AAPL").id, aapl_id);
        // 同样的快照再来一次：没有任何差异
        let d = s.replace_markets(hl, &[mk("io:AAPL", "io:AAPL", "AAPL"), mk("io:NVDA", "io:NVDA", "NVDA"), mk("io:SNDK", "io:SNDK", "SNDK")], 40).unwrap();
        assert!(d.is_empty(), "{d:?}");
        assert_eq!(d.summary(), "共 3 个 · 新增 0 · 消失 0 · 变更 0");
        assert!(matches!(s.replace_markets(999, &[], 1), Err(StoreError::NotFound)));
    }

    #[test]
    fn failed_sync_is_recorded_without_touching_markets() {
        let (s, hl, _) = setup();
        s.record_sync_failure(hl, 50, "超时").unwrap();
        let r = s.get_source(hl).unwrap().unwrap();
        assert_eq!((r.last_sync_ok, r.last_sync_error.as_deref(), r.last_sync_at, r.market_count), (Some(false), Some("超时"), Some(50), 2));
        assert_eq!(s.markets_of_sources(&[hl]).unwrap().len(), 2, "失败不影响已有数据");
    }

    #[test]
    fn list_markets_filters_pages_and_counts_pairs() {
        let (s, hl, lt) = setup();
        let nvda_hl = find(&s, hl, "io:NVDA").id;
        let nvda_lt = find(&s, lt, "15").id;
        s.create_pair(&pair(nvda_hl, nvda_lt), 1).unwrap();

        let (total, all) = s.list_markets(&MarketFilter { limit: 50, ..Default::default() }).unwrap();
        assert_eq!((total, all.len()), (4, 4));
        let nv: Vec<(&str, i64)> = all.iter().filter(|m| m.base == "NVDA").map(|m| (m.exchange.as_str(), m.pair_count)).collect();
        assert_eq!(nv.len(), 2);
        assert!(nv.iter().all(|(_, c)| *c == 1), "被匹配的市场 pair_count = 1");
        assert_eq!(all.iter().find(|m| m.base == "AAPL").unwrap().pair_count, 0);

        let f = |q: Option<&str>, ex: Option<&str>, st: Option<&str>, limit, offset| MarketFilter { q: q.map(Into::into), exchange: ex.map(Into::into), status: st.map(Into::into), source_ids: vec![], limit, offset };
        assert_eq!(s.list_markets(&f(Some("nv"), None, None, 50, 0)).unwrap().0, 2, "子串、不区分大小写，同时匹配 symbol 与 base");
        assert_eq!(s.list_markets(&f(Some("io:"), None, None, 50, 0)).unwrap().0, 2);
        assert_eq!(s.list_markets(&f(Some("%"), None, None, 50, 0)).unwrap().0, 0, "% 不是通配符");
        assert_eq!(s.list_markets(&f(None, Some("lighter"), None, 50, 0)).unwrap().0, 2);
        let (total, page) = s.list_markets(&f(None, None, None, 3, 3)).unwrap();
        assert_eq!((total, page.len()), (4, 1), "分页：总数不受 limit 影响");
        assert_eq!(s.list_markets(&MarketFilter { source_ids: vec![hl], limit: 50, ..Default::default() }).unwrap().0, 2);

        let mut s = s;
        s.replace_markets(lt, &[mk("15", "NVDA", "NVDA")], 99).unwrap();
        assert_eq!(s.list_markets(&f(None, Some("lighter"), Some("tradable"), 50, 0)).unwrap().0, 1);
        assert_eq!(s.list_markets(&f(None, Some("lighter"), Some("inactive"), 50, 0)).unwrap().0, 1, "消失的算 inactive");
        assert_eq!(s.markets_of_sources(&[]).unwrap().len(), 0);
    }

    #[test]
    fn pairs_allow_many_to_many_but_not_duplicates_and_join_both_sides() {
        let (mut s, hl, lt) = setup();
        let (xyz, _) = s.upsert_source(&src("hyperliquid", "xyz"), 1).unwrap();
        s.replace_markets(xyz, &[mk("xyz:NVDA", "xyz:NVDA", "NVDA")], 10).unwrap();
        let (io_nvda, xyz_nvda, lt_nvda) = (find(&s, hl, "io:NVDA").id, find(&s, xyz, "xyz:NVDA").id, find(&s, lt, "15").id);

        let a = s.create_pair(&pair(io_nvda, lt_nvda), 100).unwrap();
        let b = s.create_pair(&pair(xyz_nvda, lt_nvda), 101).unwrap();
        assert_ne!(a, b, "同一个 Lighter 市场可以配多个 HL 市场");
        assert!(matches!(s.create_pair(&pair(io_nvda, lt_nvda), 102), Err(StoreError::PairExists)));
        assert!(matches!(s.create_pair(&pair(io_nvda, 9999), 103), Err(StoreError::NotFound)), "引用不存在的市场");

        let v = s.get_pair(a).unwrap().unwrap();
        assert_eq!((v.hl.symbol.as_str(), v.lt.symbol.as_str(), v.hl.exchange.as_str(), v.lt.exchange.as_str()), ("io:NVDA", "NVDA", "hyperliquid", "lighter"));
        assert_eq!((v.pair.dev_bp, v.pair.dev_basis.as_deref(), v.pair.created_at), (Some(-10.0), Some("mid"), 100));
        assert_eq!(v.lt.pair_count, 2, "Lighter NVDA 被匹配了 2 次");
        assert_eq!(s.list_pairs().unwrap().len(), 2);

        s.update_pair(a, &PairPatch { symbol: Some("NVDA-io".into()), note: Some("主力".into()), state: Some("paused".into()) }, 200).unwrap();
        let v = s.get_pair(a).unwrap().unwrap();
        assert_eq!((v.pair.symbol.as_str(), v.pair.note.as_str(), v.pair.state.as_str(), v.pair.updated_at), ("NVDA-io", "主力", "paused", 200));
        s.update_pair(a, &PairPatch { note: Some("x".into()), ..Default::default() }, 201).unwrap();
        assert_eq!(s.get_pair(a).unwrap().unwrap().pair.state, "paused", "没带的字段不变");
        assert!(s.update_pair(a, &PairPatch { state: Some("bogus".into()), ..Default::default() }, 1).is_err(), "非法状态被 CHECK 拒绝");

        s.set_pair_deviation(a, 450.5, "mark", 300, Some(true)).unwrap();
        let p = s.get_pair(a).unwrap().unwrap().pair;
        assert_eq!((p.dev_bp, p.dev_basis.as_deref(), p.dev_at, p.dev_confirmed), (Some(450.5), Some("mark"), Some(300), true));
        s.set_pair_deviation(a, 5.0, "mid", 400, None).unwrap();
        assert!(s.get_pair(a).unwrap().unwrap().pair.dev_confirmed, "confirmed = None 时保持原值");

        assert!(s.delete_pair(a).unwrap() && !s.delete_pair(a).unwrap());
        assert!(matches!(s.update_pair(a, &PairPatch::default(), 1), Err(StoreError::NotFound)));
        assert!(s.get_pair(a).unwrap().is_none());
    }

    #[test]
    fn deleting_a_source_is_refused_while_its_markets_are_paired() {
        let (s, hl, lt) = setup();
        let p = s.create_pair(&pair(find(&s, hl, "io:NVDA").id, find(&s, lt, "15").id), 1).unwrap();
        let r = s.delete_source(hl);
        assert!(matches!(r, Err(StoreError::InUse(_))), "{r:?}");
        assert!(matches!(s.delete_source(lt), Err(StoreError::InUse(_))));
        assert_eq!(s.markets_of_sources(&[hl]).unwrap().len(), 2, "被拒绝时什么都没删");
        s.delete_pair(p).unwrap();
        assert!(s.delete_source(hl).unwrap());
        assert!(s.markets_of_sources(&[hl]).unwrap().is_empty(), "市场随数据源一起删除");
        assert!(!s.delete_source(hl).unwrap());
    }

    #[test]
    fn v11_allows_third_exchange_accounts_sources_and_pairs() {
        let mut s = Store::open_memory().unwrap();
        let acc = s
            .create_account(
                None,
                &crate::NewAccount {
                    exchange: "paradex".into(),
                    label: "px-1".into(),
                    network: "mainnet".into(),
                    rest_url: Some("https://api.prod.paradex.trade".into()),
                    enabled: true,
                    notes: String::new(),
                    params_json: "{}".into(),
                },
                &[],
                1,
            )
            .unwrap();
        assert_eq!(s.get_account(acc).unwrap().unwrap().exchange, "paradex");
        let (px, _) = s.upsert_source(&src("paradex", ""), 1).unwrap();
        let (hl, _) = s.upsert_source(&src("hyperliquid", ""), 1).unwrap();
        s.replace_markets(px, &[mk("BTC-USD-PERP", "BTC-USD-PERP", "BTC")], 10).unwrap();
        s.replace_markets(hl, &[mk("BTC", "BTC", "BTC")], 10).unwrap();
        let p = s.create_pair(&pair(find(&s, px, "BTC-USD-PERP").id, find(&s, hl, "BTC").id), 20).unwrap();
        let v = s.get_pair(p).unwrap().unwrap();
        assert_eq!((v.hl.exchange.as_str(), v.lt.exchange.as_str()), ("paradex", "hyperliquid"));
    }
}
