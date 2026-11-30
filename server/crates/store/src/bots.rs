//! Bot（策略模板的运行实例）与全局风控的持久化（迁移 v4）。
//!
//! 约定：
//! - Bot = 一个策略模板 + 一批匹配对 + 运行方式（paper / live）。`strategy_id` 与匹配对都是 `RESTRICT`：
//!   还有 Bot 在用，就不能删模板、不能解除匹配；
//! - “一个匹配对同一时间只属于一个**运行中**的 Bot”靠 `runtime_claims`（主键 `(kind, key)`）原子保证，
//!   Bot 启动时在一个事务里认领、停止时释放，进程重启时整张表清空重来（不会留下陈旧的占用）；
//! - 全局风控限额只有一行（`risk_settings.id = 1`），和模板一样带版本号与完整快照历史；kill 等级也存在这里，
//!   重启后恢复——Bot 一律以暂停启动，但 kill 不会因为重启而悄悄解除；
//! - Bot 的事件（成交、开平仓、告警、控制动作）进 `bot_events`，保留 14 天；PnL 曲线由其中的 `LotClosed` 算出。

use crate::catalog::is_fk;
use crate::{Result, Store, StoreError};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;

pub(crate) const SCHEMA_V9: &str = "ALTER TABLE bots ADD COLUMN sizing_json TEXT NOT NULL DEFAULT '';";

/// 迁移 v13：按作用域（venue / account / bot）的精细 kill 开关。
pub(crate) const SCHEMA_V13: &str = "
CREATE TABLE risk_kill_scopes (
  scope_type TEXT NOT NULL CHECK (scope_type IN ('venue','account','bot')),
  scope_id   TEXT NOT NULL,
  kill_level INTEGER NOT NULL,
  reason     TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (scope_type, scope_id)
);
";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KillScopeRow {
    pub scope_type: String,
    pub scope_id: String,
    pub kill_level: i64,
    pub reason: String,
    pub updated_at: i64,
}

pub(crate) const SCHEMA_V4: &str = "
CREATE TABLE bots (
  id                     INTEGER PRIMARY KEY AUTOINCREMENT,
  name                   TEXT NOT NULL UNIQUE,
  note                   TEXT NOT NULL DEFAULT '',
  strategy_id            INTEGER NOT NULL REFERENCES strategies(id) ON DELETE RESTRICT,
  mode                   TEXT NOT NULL DEFAULT 'paper' CHECK (mode IN ('paper','live')),
  desired_running        INTEGER NOT NULL DEFAULT 0,
  algo                   TEXT NOT NULL DEFAULT 'e1' CHECK (algo IN ('e1','e3')),
  first_leg              TEXT NOT NULL DEFAULT 'hyperliquid' CHECK (first_leg IN ('hyperliquid','lighter','auto')),
  paper_cfg_json         TEXT NOT NULL DEFAULT '{}',
  created_at             INTEGER NOT NULL,
  updated_at             INTEGER NOT NULL
);
CREATE TABLE bot_pairs (
  bot_id         INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  market_pair_id INTEGER NOT NULL REFERENCES market_pairs(id) ON DELETE RESTRICT,
  session_kind   TEXT NOT NULL CHECK (session_kind IN ('nyse','24x7')),
  enabled        INTEGER NOT NULL DEFAULT 1,
  position       INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (bot_id, market_pair_id)
);
CREATE INDEX idx_bot_pairs_pair ON bot_pairs(market_pair_id);
CREATE TABLE runtime_claims (
  kind   TEXT NOT NULL,
  key    INTEGER NOT NULL,
  bot_id INTEGER NOT NULL,
  PRIMARY KEY (kind, key)
);
CREATE TABLE risk_settings (
  id          INTEGER PRIMARY KEY CHECK (id = 1),
  limits_json TEXT NOT NULL,
  version     INTEGER NOT NULL,
  kill_level  INTEGER NOT NULL DEFAULT 0,
  updated_at  INTEGER NOT NULL
);
CREATE TABLE risk_history (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  version       INTEGER NOT NULL UNIQUE,
  ts            INTEGER NOT NULL,
  actor         TEXT NOT NULL,
  note          TEXT NOT NULL DEFAULT '',
  changes_json  TEXT NOT NULL,
  snapshot_json TEXT NOT NULL
);
CREATE TABLE risk_pair_state (
  market_pair_id INTEGER PRIMARY KEY REFERENCES market_pairs(id) ON DELETE CASCADE,
  disabled       INTEGER NOT NULL DEFAULT 0,
  reason         TEXT NOT NULL DEFAULT '',
  updated_at     INTEGER NOT NULL
);
CREATE TABLE bot_events (
  id     INTEGER PRIMARY KEY AUTOINCREMENT,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  ts     INTEGER NOT NULL,
  kind   TEXT NOT NULL,
  level  TEXT NOT NULL DEFAULT 'info',
  json   TEXT NOT NULL
);
CREATE INDEX idx_bot_events ON bot_events(bot_id, id);
CREATE INDEX idx_bot_events_kind ON bot_events(bot_id, kind, ts);
";

// ---------------------------------------------------------------- Bot

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotRow {
    pub id: i64,
    pub name: String,
    pub note: String,
    pub strategy_id: i64,
    /// `paper` / `live`
    pub mode: String,
    /// 上次是不是在运行：进程重启后据此恢复（以暂停状态）
    pub desired_running: bool,
    /// 当前支持 `e1`（taker / taker）。旧库可能含有其他算法。
    pub algo: String,
    pub first_leg: String,
    /// 纸面交易所的参数（JSON）；接口层解析后输出
    #[serde(skip_serializing)]
    pub paper_cfg_json: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing)]
    pub sizing_json: String,
}

const BOT_COLS: &str = "id, name, note, strategy_id, mode, desired_running, algo, first_leg, paper_cfg_json, created_at, updated_at, sizing_json";

fn bot_of(r: &Row<'_>) -> rusqlite::Result<BotRow> {
    Ok(BotRow {
        id: r.get(0)?,
        name: r.get(1)?,
        note: r.get(2)?,
        strategy_id: r.get(3)?,
        mode: r.get(4)?,
        desired_running: r.get::<_, i64>(5)? != 0,
        algo: r.get(6)?,
        first_leg: r.get(7)?,
        paper_cfg_json: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        sizing_json: r.get(11)?,
    })
}

#[derive(Debug, Clone)]
pub struct NewBot {
    pub name: String,
    pub note: String,
    pub strategy_id: i64,
    pub mode: String,
    pub algo: String,
    pub first_leg: String,
    pub paper_cfg_json: String,
    pub sizing_json: String,
}

#[derive(Debug, Clone, Default)]
pub struct BotPatch {
    pub name: Option<String>,
    pub note: Option<String>,
    pub strategy_id: Option<i64>,
    pub algo: Option<String>,
    pub first_leg: Option<String>,
    pub paper_cfg_json: Option<String>,
    pub sizing_json: Option<String>,
}

pub(crate) const SCHEMA_V14: &str = "
ALTER TABLE bot_pairs ADD COLUMN overrides_json TEXT NOT NULL DEFAULT '{}';
";

/// 迁移 v15：三层风控解耦——将原全局 `risk_settings` 中属于价差套利专属的
/// `delta_neutral`（单品种上限 / 净 Delta / 单腿杠杆）与 `stop_edge`（止损 / 边际衰减）
/// 回填进已有策略模板 `strategies.params_json`，并从 `risk_settings.limits_json` 清理已迁移字段。
pub(crate) const SCHEMA_V15: &str = "
UPDATE strategies
SET params_json = json_set(
  params_json,
  '$.trade.delta_neutral',
  COALESCE(
    json_extract(params_json, '$.trade.delta_neutral'),
    json_object(
      'max_pair_notional_usd', COALESCE((SELECT json_extract(limits_json, '$.max_pair_notional_usd') FROM risk_settings WHERE id = 1), 5000.0),
      'max_net_delta_usd', COALESCE((SELECT json_extract(limits_json, '$.max_net_delta_usd') FROM risk_settings WHERE id = 1), 300.0),
      'max_net_delta_frac', COALESCE((SELECT json_extract(limits_json, '$.max_net_delta_frac') FROM risk_settings WHERE id = 1), 0.02),
      'max_leg_leverage', COALESCE((SELECT json_extract(limits_json, '$.max_leg_leverage') FROM risk_settings WHERE id = 1), 3.0)
    )
  ),
  '$.trade.stop_edge',
  COALESCE(
    json_extract(params_json, '$.trade.stop_edge'),
    json_object(
      'stop_floor_bp', COALESCE((SELECT json_extract(limits_json, '$.stop_floor_bp') FROM risk_settings WHERE id = 1), 20.0),
      'stop_sigma_mult', COALESCE((SELECT json_extract(limits_json, '$.stop_sigma_mult') FROM risk_settings WHERE id = 1), 4.0),
      'stop_cooldown_ms', COALESCE((SELECT json_extract(limits_json, '$.stop_cooldown_ms') FROM risk_settings WHERE id = 1), 900000),
      'stop_confirm_ms', COALESCE((SELECT json_extract(limits_json, '$.stop_confirm_ms') FROM risk_settings WHERE id = 1), 2500),
      'trade_loss_mult', COALESCE((SELECT json_extract(limits_json, '$.trade_loss_mult') FROM risk_settings WHERE id = 1), 2.0),
      'edge_ewma_window', COALESCE((SELECT json_extract(limits_json, '$.edge_ewma_window') FROM risk_settings WHERE id = 1), 50.0),
      'edge_degrade_below', COALESCE((SELECT json_extract(limits_json, '$.edge_degrade_below') FROM risk_settings WHERE id = 1), 0.5),
      'edge_disable_below', COALESCE((SELECT json_extract(limits_json, '$.edge_disable_below') FROM risk_settings WHERE id = 1), 0.2),
      'edge_degrade_mult', COALESCE((SELECT json_extract(limits_json, '$.edge_degrade_mult') FROM risk_settings WHERE id = 1), 1.5),
      'edge_min_samples', COALESCE((SELECT json_extract(limits_json, '$.edge_min_samples') FROM risk_settings WHERE id = 1), 10)
    )
  )
)
WHERE json_valid(params_json) AND json_type(params_json, '$.trade') = 'object';

UPDATE risk_settings
SET limits_json = json_remove(
  limits_json,
  '$.max_pair_notional_usd',
  '$.max_net_delta_usd',
  '$.max_net_delta_frac',
  '$.max_leg_leverage',
  '$.trade_loss_mult',
  '$.edge_ewma_window',
  '$.edge_degrade_below',
  '$.edge_disable_below',
  '$.edge_degrade_mult',
  '$.edge_min_samples',
  '$.stop_floor_bp',
  '$.stop_sigma_mult',
  '$.stop_cooldown_ms',
  '$.stop_confirm_ms'
)
WHERE id = 1 AND json_valid(limits_json);
";

/// 迁移 v16：多策略标的与状态泛化——
/// 1) `strategies` 新增 `kind` 列（默认 `'spread_arb'`）；
/// 2) 新增通用标的绑定表 `bot_targets`（支持 `'market_pair'` 与 `'market'`）并回填 `bot_pairs`；
/// 3) 放宽 `bot_live_legs.leg` 约束以允许 `'single'`（单所单腿实盘）；
/// 4) 新增通用持久化状态表 `bot_state` 并回填 `bot_lots`。
pub(crate) const SCHEMA_V16: &str = "
CREATE TABLE strategies_new (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  name        TEXT NOT NULL UNIQUE,
  note        TEXT NOT NULL DEFAULT '',
  kind        TEXT NOT NULL DEFAULT 'spread_arb',
  params_json TEXT NOT NULL,
  version     INTEGER NOT NULL DEFAULT 1,
  archived    INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
INSERT INTO strategies_new (id, name, note, kind, params_json, version, archived, created_at, updated_at)
  SELECT id, name, note, CASE WHEN kind IN ('spread','') THEN 'spread_arb' ELSE kind END, params_json, version, archived, created_at, updated_at
  FROM strategies;
DROP TABLE strategies;
ALTER TABLE strategies_new RENAME TO strategies;

CREATE TABLE bot_targets (
  bot_id         INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  target_type    TEXT NOT NULL CHECK (target_type IN ('market_pair','market')),
  target_id      INTEGER NOT NULL,
  session_kind   TEXT NOT NULL CHECK (session_kind IN ('nyse','24x7')),
  enabled        INTEGER NOT NULL DEFAULT 1,
  position       INTEGER NOT NULL DEFAULT 0,
  overrides_json TEXT NOT NULL DEFAULT '{}',
  PRIMARY KEY (bot_id, target_type, target_id)
);
CREATE INDEX idx_bot_targets_ref ON bot_targets(target_type, target_id);
INSERT OR IGNORE INTO bot_targets (bot_id, target_type, target_id, session_kind, enabled, position, overrides_json)
  SELECT bot_id, 'market_pair', market_pair_id, session_kind, enabled, position, overrides_json FROM bot_pairs;

CREATE TABLE bot_live_legs_new (
  bot_id       INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  leg          TEXT NOT NULL CHECK (length(leg) > 0),
  account_id   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
  venue_id     TEXT NOT NULL,
  tier         TEXT NOT NULL DEFAULT '',
  options_json TEXT NOT NULL DEFAULT '{}',
  PRIMARY KEY (bot_id, leg)
);
CREATE INDEX idx_bot_live_legs_account_new ON bot_live_legs_new(account_id);
INSERT INTO bot_live_legs_new SELECT bot_id, leg, account_id, venue_id, tier, options_json FROM bot_live_legs;
DROP TABLE bot_live_legs;
ALTER TABLE bot_live_legs_new RENAME TO bot_live_legs;

CREATE TABLE bot_state (
  bot_id        INTEGER PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
  strategy_kind TEXT NOT NULL DEFAULT 'spread_arb',
  ts            INTEGER NOT NULL,
  json          TEXT NOT NULL
);
INSERT OR IGNORE INTO bot_state (bot_id, strategy_kind, ts, json)
  SELECT bot_id, 'spread_arb', ts, json FROM bot_lots;
";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotTargetRow {
    pub bot_id: i64,
    /// `'market_pair'` 或 `'market'`
    pub target_type: String,
    pub target_id: i64,
    pub session_kind: String,
    pub enabled: bool,
    pub position: i64,
    pub overrides_json: String,
}

#[derive(Debug, Clone)]
pub struct BotTargetInput {
    pub target_type: String,
    pub target_id: i64,
    pub session_kind: String,
    pub enabled: bool,
    pub overrides_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotStateRow {
    pub bot_id: i64,
    pub strategy_kind: String,
    pub ts: i64,
    pub json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotPairRow {
    pub bot_id: i64,
    pub market_pair_id: i64,
    pub session_kind: String,
    pub enabled: bool,
    pub position: i64,
    pub overrides_json: String,
}

/// 写入 Bot 的一个匹配对：(匹配对 id, 时段类型, 是否启用, 品种参数覆写 JSON)
pub type BotPairInput = (i64, String, bool, String);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotEventRow {
    pub id: i64,
    pub bot_id: i64,
    pub ts: i64,
    pub kind: String,
    /// `info` / `warn` / `alert`（P0 / P1 = alert，P2 = warn）
    pub level: String,
    /// 事件的完整 JSON；接口层解析后输出
    #[serde(skip_serializing)]
    pub json: String,
}

/// `level = "alert"` 的事件只会是这几种类型（`moi_runtime::bot::level_of`：`Alert` 的 P0 / P1 和 `GuardFreeze`）。
/// `recent_alert_events` 靠它走索引；运行时那边有测试盯着两边不走样。
pub const ALERT_EVENT_KINDS: [&str; 2] = ["Alert", "GuardFreeze"];

/// 一条告警级事件 + 它所属 Bot 的名称和模式
#[derive(Debug, Clone, PartialEq)]
pub struct AlertEventRow {
    pub event: BotEventRow,
    pub bot_name: String,
    /// 实盘 Bot（真钱）的告警
    pub live: bool,
}

/// 待写入的事件
#[derive(Debug, Clone)]
pub struct NewBotEvent {
    pub bot_id: i64,
    pub ts: i64,
    pub kind: String,
    pub level: String,
    pub json: String,
}

// ---------------------------------------------------------------- 全局风控

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RiskSettings {
    /// 限额（JSON，`RiskLimits`）；接口层解析后输出
    #[serde(skip_serializing)]
    pub limits_json: String,
    pub version: i64,
    /// 0 = 没有 kill；1–4 = kill 等级（重启后保持）
    pub kill_level: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RiskHistoryRow {
    pub version: i64,
    pub ts: i64,
    pub actor: String,
    pub note: String,
    #[serde(skip_serializing)]
    pub changes_json: String,
    #[serde(skip_serializing)]
    pub snapshot_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairStateRow {
    pub market_pair_id: i64,
    pub disabled: bool,
    pub reason: String,
    pub updated_at: i64,
}

fn is_name_taken(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation && f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
}

impl Store {
    // ------------------------------------------------------------ Bot

    /// 新建 Bot 和它的匹配对（一个事务）。名称重复 → `LabelTaken`；模板或匹配对不存在 → `Data`。
    pub fn create_bot(&mut self, nb: &NewBot, pairs: &[BotPairInput], now_ms: i64) -> Result<BotRow> {
        let tx = self.conn.transaction()?;
        match tx.execute(
            "INSERT INTO bots (name, note, strategy_id, mode, desired_running, algo, first_leg, paper_cfg_json, created_at, updated_at, sizing_json) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?8, ?9)",
            params![nb.name, nb.note, nb.strategy_id, nb.mode, nb.algo, nb.first_leg, nb.paper_cfg_json, now_ms, nb.sizing_json],
        ) {
            Ok(_) => {}
            Err(e) if is_name_taken(&e) => return Err(StoreError::LabelTaken(nb.name.clone())),
            Err(e) if is_fk(&e) => return Err(StoreError::Data("策略模板不存在".into())),
            Err(e) => return Err(e.into()),
        }
        let id = tx.last_insert_rowid();
        insert_bot_pairs(&tx, id, pairs)?;
        let row = tx.query_row(&format!("SELECT {BOT_COLS} FROM bots WHERE id=?1"), params![id], bot_of)?;
        tx.commit()?;
        Ok(row)
    }

    /// 旧版实例的配置和历史仍可从数据库读取，只列出当前支持的算法。
    pub fn list_bots(&self) -> Result<Vec<BotRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {BOT_COLS} FROM bots WHERE algo = 'e1' ORDER BY id"))?;
        let rows = st.query_map([], bot_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_bot(&self, id: i64) -> Result<Option<BotRow>> {
        Ok(self.conn.query_row(&format!("SELECT {BOT_COLS} FROM bots WHERE id=?1"), params![id], bot_of).optional()?)
    }

    pub fn update_bot(&self, id: i64, p: &BotPatch, now_ms: i64) -> Result<BotRow> {
        if self.get_bot(id)?.is_none() {
            return Err(StoreError::NotFound);
        }
        match self.conn.execute(
            "UPDATE bots SET name = COALESCE(?2, name), note = COALESCE(?3, note), strategy_id = COALESCE(?4, strategy_id), algo = COALESCE(?5, algo),
                    first_leg = COALESCE(?6, first_leg), paper_cfg_json = COALESCE(?7, paper_cfg_json), updated_at = ?8,
                    sizing_json = COALESCE(?9, sizing_json) WHERE id = ?1",
            params![id, p.name, p.note, p.strategy_id, p.algo, p.first_leg, p.paper_cfg_json, now_ms, p.sizing_json],
        ) {
            Ok(_) => {}
            Err(e) if is_name_taken(&e) => return Err(StoreError::LabelTaken(p.name.clone().unwrap_or_default())),
            Err(e) if is_fk(&e) => return Err(StoreError::Data("策略模板不存在".into())),
            Err(e) => return Err(e.into()),
        }
        self.get_bot(id)?.ok_or(StoreError::NotFound)
    }

    pub fn set_bot_desired(&self, id: i64, running: bool) -> Result<()> {
        self.conn.execute("UPDATE bots SET desired_running = ?2 WHERE id = ?1", params![id, running as i64])?;
        Ok(())
    }

    pub fn delete_bot(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM bots WHERE id=?1", params![id])? > 0)
    }

    pub fn bot_pairs(&self, bot_id: i64) -> Result<Vec<BotPairRow>> {
        let mut st = self.conn.prepare("SELECT bot_id, market_pair_id, session_kind, enabled, position, overrides_json FROM bot_pairs WHERE bot_id=?1 ORDER BY position, market_pair_id")?;
        let rows = st.query_map(params![bot_id], bot_pair_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 全部 Bot 的匹配对（列表页用，避免 N+1）
    pub fn all_bot_pairs(&self) -> Result<Vec<BotPairRow>> {
        let mut st = self.conn.prepare("SELECT bot_id, market_pair_id, session_kind, enabled, position, overrides_json FROM bot_pairs ORDER BY bot_id, position, market_pair_id")?;
        let rows = st.query_map([], bot_pair_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 整体替换 Bot 的匹配对（一个事务；不存在的匹配对 → `Data`，整个替换回滚）
    pub fn set_bot_pairs(&mut self, bot_id: i64, pairs: &[BotPairInput]) -> Result<()> {
        let tx = self.conn.transaction()?;
        let exists: bool = tx.query_row("SELECT 1 FROM bots WHERE id=?1", params![bot_id], |_| Ok(true)).optional()?.unwrap_or(false);
        if !exists {
            return Err(StoreError::NotFound);
        }
        tx.execute("DELETE FROM bot_pairs WHERE bot_id=?1", params![bot_id])?;
        insert_bot_pairs(&tx, bot_id, pairs)?;
        tx.commit()?;
        Ok(())
    }

    /// 在用某个匹配对的 Bot 名（解除匹配前给人看原因）
    pub fn bots_using_pair(&self, market_pair_id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT b.name FROM bot_pairs p JOIN bots b ON b.id = p.bot_id WHERE p.market_pair_id=?1 ORDER BY b.name")?;
        let rows = st.query_map(params![market_pair_id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------ 认领

    /// 原子地认领一批匹配对（一个事务）。有任何一个已被别的 Bot 占着就**一个都不占**，返回冲突的 `(匹配对 id, 占用它的 bot id)`。
    pub fn claim_pairs(&mut self, bot_id: i64, pair_ids: &[i64]) -> Result<Vec<(i64, i64)>> {
        let tx = self.conn.transaction()?;
        let mut conflicts = Vec::new();
        for pid in pair_ids {
            let owner: Option<i64> = tx.query_row("SELECT bot_id FROM runtime_claims WHERE kind='pair' AND key=?1", params![pid], |r| r.get(0)).optional()?;
            if let Some(o) = owner.filter(|o| *o != bot_id) {
                conflicts.push((*pid, o));
            }
        }
        if conflicts.is_empty() {
            for pid in pair_ids {
                tx.execute("INSERT OR REPLACE INTO runtime_claims (kind, key, bot_id) VALUES ('pair', ?1, ?2)", params![pid, bot_id])?;
            }
            tx.commit()?;
        }
        Ok(conflicts)
    }

    pub fn release_claims(&self, bot_id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM runtime_claims WHERE bot_id=?1", params![bot_id])?;
        Ok(())
    }

    /// 进程启动时调用：上一次运行留下的占用全部作废
    pub fn clear_claims(&self) -> Result<()> {
        self.conn.execute("DELETE FROM runtime_claims", [])?;
        Ok(())
    }

    /// 当前所有占用：(匹配对 id, bot id)
    pub fn pair_claims(&self) -> Result<Vec<(i64, i64)>> {
        let mut st = self.conn.prepare("SELECT key, bot_id FROM runtime_claims WHERE kind='pair' ORDER BY key")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------ 事件

    pub fn insert_bot_events(&mut self, events: &[NewBotEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare("INSERT INTO bot_events (bot_id, ts, kind, level, json) VALUES (?1, ?2, ?3, ?4, ?5)")?;
            for e in events {
                match st.execute(params![e.bot_id, e.ts, e.kind, e.level, e.json]) {
                    Ok(_) => {}
                    // Bot 在事件落库前被删了：丢弃这一条，不影响同批其它 Bot 的事件
                    Err(err) if is_fk(&err) => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 事件查询。给了 `after_id`：返回 id 更大的（升序，前端按游标追加新事件）；没给：返回最新的 `limit` 条（降序）。
    pub fn bot_events(&self, bot_id: i64, after_id: Option<i64>, kind: Option<&str>, limit: usize) -> Result<Vec<BotEventRow>> {
        let limit = limit.clamp(1, 1000) as i64;
        let (order, cmp) = if after_id.is_some() { ("ASC", ">") } else { ("DESC", ">") };
        let sql = format!(
            "SELECT id, bot_id, ts, kind, level, json FROM bot_events WHERE bot_id=?1 AND id {cmp} ?2 \
             AND kind <> 'Maker' AND (?3 IS NULL OR kind = ?3) ORDER BY id {order} LIMIT ?4"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st
            .query_map(params![bot_id, after_id.unwrap_or(0), kind, limit], |r| Ok(BotEventRow { id: r.get(0)?, bot_id: r.get(1)?, ts: r.get(2)?, kind: r.get(3)?, level: r.get(4)?, json: r.get(5)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 某类事件按时间升序（算 PnL 曲线用）
    pub fn bot_events_of_kind(&self, bot_id: i64, kind: &str, from_ts: i64, limit: usize) -> Result<Vec<BotEventRow>> {
        let mut st = self.conn.prepare("SELECT id, bot_id, ts, kind, level, json FROM bot_events WHERE bot_id=?1 AND kind=?2 AND ts>=?3 ORDER BY ts, id LIMIT ?4")?;
        let rows = st
            .query_map(params![bot_id, kind, from_ts, limit as i64], |r| Ok(BotEventRow { id: r.get(0)?, bot_id: r.get(1)?, ts: r.get(2)?, kind: r.get(3)?, level: r.get(4)?, json: r.get(5)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 所有 Bot 最近的告警级事件（新的在前），带上 Bot 的名称和模式——给界面右上角的通知用。
    ///
    /// 告警级事件只可能是 `ALERT_EVENT_KINDS` 里的类型，所以按 Bot 逐个走 `(bot_id, kind, ts)` 索引就够了，
    /// 不用扫整张事件表（表里绝大多数是成交之类的普通事件）。`CROSS JOIN` 是为了固定“先 Bot、后事件”的连接顺序。
    pub fn recent_alert_events(&self, limit: usize) -> Result<Vec<AlertEventRow>> {
        let mut st = self.conn.prepare_cached(
            "SELECT e.id, e.bot_id, e.ts, e.kind, e.level, e.json, b.name, b.mode FROM bots b CROSS JOIN bot_events e \
             WHERE e.bot_id = b.id AND b.algo = 'e1' AND e.kind IN ('Alert', 'GuardFreeze') AND e.level = 'alert' ORDER BY e.id DESC LIMIT ?1",
        )?;
        let rows = st
            .query_map(params![limit.clamp(1, 500) as i64], |r| {
                Ok(AlertEventRow { event: BotEventRow { id: r.get(0)?, bot_id: r.get(1)?, ts: r.get(2)?, kind: r.get(3)?, level: r.get(4)?, json: r.get(5)? }, bot_name: r.get(6)?, live: r.get::<_, String>(7)? == "live" })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn prune_bot_events(&self, before_ts: i64) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM bot_events WHERE ts < ?1", params![before_ts])?)
    }

    // ------------------------------------------------------------ 全局风控

    pub fn get_risk_settings(&self) -> Result<Option<RiskSettings>> {
        Ok(self
            .conn
            .query_row("SELECT limits_json, version, kill_level, updated_at FROM risk_settings WHERE id=1", [], |r| Ok(RiskSettings { limits_json: r.get(0)?, version: r.get(1)?, kill_level: r.get(2)?, updated_at: r.get(3)? }))
            .optional()?)
    }

    /// 第一次用时写入默认限额（版本 1）。已有就什么都不做。返回当前设置。
    pub fn init_risk_settings(&mut self, limits_json: &str, now_ms: i64) -> Result<RiskSettings> {
        let tx = self.conn.transaction()?;
        let n = tx.execute("INSERT OR IGNORE INTO risk_settings (id, limits_json, version, kill_level, updated_at) VALUES (1, ?1, 1, 0, ?2)", params![limits_json, now_ms])?;
        if n == 1 {
            tx.execute("INSERT INTO risk_history (version, ts, actor, note, changes_json, snapshot_json) VALUES (1, ?1, 'system', '初始默认限额', '[]', ?2)", params![now_ms, limits_json])?;
        }
        let s = tx.query_row("SELECT limits_json, version, kill_level, updated_at FROM risk_settings WHERE id=1", [], |r| Ok(RiskSettings { limits_json: r.get(0)?, version: r.get(1)?, kill_level: r.get(2)?, updated_at: r.get(3)? }))?;
        tx.commit()?;
        Ok(s)
    }

    /// 应用新版本限额（乐观并发，同模板参数）
    pub fn apply_risk_limits(&mut self, expect_version: i64, limits_json: &str, changes_json: &str, actor: &str, note: &str, now_ms: i64) -> Result<RiskSettings> {
        let tx = self.conn.transaction()?;
        let n = tx.execute("UPDATE risk_settings SET limits_json=?2, version=version+1, updated_at=?3 WHERE id=1 AND version=?1", params![expect_version, limits_json, now_ms])?;
        if n == 0 {
            let cur: Option<i64> = tx.query_row("SELECT version FROM risk_settings WHERE id=1", [], |r| r.get(0)).optional()?;
            return Err(match cur {
                None => StoreError::NotFound,
                Some(current) => StoreError::VersionConflict { current },
            });
        }
        tx.execute("INSERT INTO risk_history (version, ts, actor, note, changes_json, snapshot_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![expect_version + 1, now_ms, actor, note, changes_json, limits_json])?;
        let s = tx.query_row("SELECT limits_json, version, kill_level, updated_at FROM risk_settings WHERE id=1", [], |r| Ok(RiskSettings { limits_json: r.get(0)?, version: r.get(1)?, kill_level: r.get(2)?, updated_at: r.get(3)? }))?;
        tx.commit()?;
        Ok(s)
    }

    pub fn set_kill_level(&self, level: i64, now_ms: i64) -> Result<()> {
        let n = self.conn.execute("UPDATE risk_settings SET kill_level=?1, updated_at=?2 WHERE id=1", params![level.clamp(0, 4), now_ms])?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub fn set_kill_scope(&self, scope_type: &str, scope_id: &str, level: i64, reason: &str, now_ms: i64) -> Result<()> {
        let lvl = level.clamp(0, 4);
        if lvl == 0 {
            self.conn.execute("DELETE FROM risk_kill_scopes WHERE scope_type=?1 AND scope_id=?2", params![scope_type, scope_id])?;
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO risk_kill_scopes (scope_type, scope_id, kill_level, reason, updated_at) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(scope_type, scope_id) DO UPDATE SET kill_level=?3, reason=?4, updated_at=?5",
            params![scope_type, scope_id, lvl, reason, now_ms],
        )?;
        Ok(())
    }

    pub fn clear_kill_scope(&self, scope_type: &str, scope_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM risk_kill_scopes WHERE scope_type=?1 AND scope_id=?2", params![scope_type, scope_id])?;
        Ok(())
    }

    pub fn clear_all_kill_scopes(&self) -> Result<()> {
        self.conn.execute("DELETE FROM risk_kill_scopes", [])?;
        Ok(())
    }

    pub fn list_kill_scopes(&self) -> Result<Vec<KillScopeRow>> {
        let mut st = self.conn.prepare("SELECT scope_type, scope_id, kill_level, reason, updated_at FROM risk_kill_scopes WHERE kill_level > 0 ORDER BY scope_type, scope_id")?;
        let rows = st
            .query_map([], |r| Ok(KillScopeRow { scope_type: r.get(0)?, scope_id: r.get(1)?, kill_level: r.get(2)?, reason: r.get(3)?, updated_at: r.get(4)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn risk_history(&self, limit: usize) -> Result<Vec<RiskHistoryRow>> {
        let mut st = self.conn.prepare("SELECT version, ts, actor, note, changes_json, snapshot_json FROM risk_history ORDER BY version DESC LIMIT ?1")?;
        let rows = st
            .query_map(params![limit as i64], |r| Ok(RiskHistoryRow { version: r.get(0)?, ts: r.get(1)?, actor: r.get(2)?, note: r.get(3)?, changes_json: r.get(4)?, snapshot_json: r.get(5)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn risk_history_at(&self, version: i64) -> Result<Option<RiskHistoryRow>> {
        Ok(self
            .conn
            .query_row("SELECT version, ts, actor, note, changes_json, snapshot_json FROM risk_history WHERE version=?1", params![version], |r| {
                Ok(RiskHistoryRow { version: r.get(0)?, ts: r.get(1)?, actor: r.get(2)?, note: r.get(3)?, changes_json: r.get(4)?, snapshot_json: r.get(5)? })
            })
            .optional()?)
    }

    pub fn set_pair_disabled(&self, market_pair_id: i64, disabled: bool, reason: &str, now_ms: i64) -> Result<()> {
        match self.conn.execute(
            "INSERT INTO risk_pair_state (market_pair_id, disabled, reason, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(market_pair_id) DO UPDATE SET disabled=?2, reason=?3, updated_at=?4",
            params![market_pair_id, disabled as i64, reason, now_ms],
        ) {
            Ok(_) => Ok(()),
            Err(e) if is_fk(&e) => Err(StoreError::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    pub fn list_pair_states(&self) -> Result<Vec<PairStateRow>> {
        let mut st = self.conn.prepare("SELECT market_pair_id, disabled, reason, updated_at FROM risk_pair_state WHERE disabled=1 ORDER BY market_pair_id")?;
        let rows = st.query_map([], |r| Ok(PairStateRow { market_pair_id: r.get(0)?, disabled: r.get::<_, i64>(1)? != 0, reason: r.get(2)?, updated_at: r.get(3)? }))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------ 通用标的（bot_targets）与通用状态（bot_state）

    pub fn list_bot_targets(&self, bot_id: i64) -> Result<Vec<BotTargetRow>> {
        let mut st = self.conn.prepare(
            "SELECT bot_id, target_type, target_id, session_kind, enabled, position, overrides_json
             FROM bot_targets WHERE bot_id = ?1 ORDER BY position, target_type, target_id",
        )?;
        let rows = st.query_map(params![bot_id], bot_target_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn all_bot_targets(&self) -> Result<Vec<BotTargetRow>> {
        let mut st = self.conn.prepare(
            "SELECT bot_id, target_type, target_id, session_kind, enabled, position, overrides_json
             FROM bot_targets ORDER BY bot_id, position, target_type, target_id",
        )?;
        let rows = st.query_map([], bot_target_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_bot_targets(&mut self, bot_id: i64, targets: &[BotTargetInput]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM bot_targets WHERE bot_id = ?1", params![bot_id])?;
        for (pos, t) in targets.iter().enumerate() {
            let ov = if t.overrides_json.trim().is_empty() { "{}" } else { t.overrides_json.as_str() };
            tx.execute(
                "INSERT INTO bot_targets (bot_id, target_type, target_id, session_kind, enabled, position, overrides_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![bot_id, t.target_type, t.target_id, t.session_kind, t.enabled as i64, pos as i64, ov],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_bot_state(&self, bot_id: i64) -> Result<Option<BotStateRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT bot_id, strategy_kind, ts, json FROM bot_state WHERE bot_id = ?1",
                params![bot_id],
                |r| Ok(BotStateRow { bot_id: r.get(0)?, strategy_kind: r.get(1)?, ts: r.get(2)?, json: r.get(3)? }),
            )
            .optional()?)
    }

    pub fn save_bot_state(&self, bot_id: i64, strategy_kind: &str, ts: i64, json: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO bot_state (bot_id, strategy_kind, ts, json) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(bot_id) DO UPDATE SET strategy_kind=?2, ts=?3, json=?4",
            params![bot_id, strategy_kind, ts, json],
        )?;
        Ok(())
    }

    pub fn clear_bot_state(&self, bot_id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM bot_state WHERE bot_id = ?1", params![bot_id])?;
        Ok(())
    }
}

fn bot_target_of(r: &Row<'_>) -> rusqlite::Result<BotTargetRow> {
    Ok(BotTargetRow {
        bot_id: r.get(0)?,
        target_type: r.get(1)?,
        target_id: r.get(2)?,
        session_kind: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        position: r.get(5)?,
        overrides_json: r.get(6)?,
    })
}

fn bot_pair_of(r: &Row<'_>) -> rusqlite::Result<BotPairRow> {
    Ok(BotPairRow {
        bot_id: r.get(0)?,
        market_pair_id: r.get(1)?,
        session_kind: r.get(2)?,
        enabled: r.get::<_, i64>(3)? != 0,
        position: r.get(4)?,
        overrides_json: r.get(5)?,
    })
}

fn insert_bot_pairs(tx: &rusqlite::Transaction<'_>, bot_id: i64, pairs: &[BotPairInput]) -> Result<()> {
    for (pos, (pid, kind, enabled, overrides_json)) in pairs.iter().enumerate() {
        let ov = if overrides_json.trim().is_empty() { "{}" } else { overrides_json.as_str() };
        match tx.execute(
            "INSERT INTO bot_pairs (bot_id, market_pair_id, session_kind, enabled, position, overrides_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![bot_id, pid, kind, *enabled as i64, pos as i64, ov],
        ) {
            Ok(_) => {}
            Err(e) if is_fk(&e) => return Err(StoreError::Data(format!("匹配对 {pid} 不存在"))),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{NewMarket, NewPair, NewSource};

    fn make_pair(s: &mut Store, hl_coin: &str) -> i64 {
        let src = |ex: &str, url: &str| NewSource { exchange: ex.into(), network: "n".into(), rest_url: url.into(), dex: String::new(), label: format!("{ex}-{hl_coin}"), origin: "manual".into() };
        let hl = s.upsert_source(&src("hyperliquid", &format!("https://hl/{hl_coin}")), 1).unwrap().0;
        let lt = s.upsert_source(&src("lighter", &format!("https://lt/{hl_coin}")), 1).unwrap().0;
        let mk = |ext: &str| NewMarket {
            ext_id: ext.into(), symbol: ext.into(), base: "X".into(), status: "active".into(), size_decimals: 3, price_decimals: Some(2), min_base: None, min_quote: None, max_leverage: None,
            mark_px: Some(100.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: "{}".into(),
        };
        s.replace_markets(hl, &[mk(hl_coin)], 2).unwrap();
        s.replace_markets(lt, &[mk("15")], 2).unwrap();
        let (h, l) = (s.markets_of_sources(&[hl]).unwrap()[0].id, s.markets_of_sources(&[lt]).unwrap()[0].id);
        s.create_pair(&NewPair { symbol: hl_coin.into(), hl_market_id: h, lt_market_id: l, state: "active".into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false }, 3).unwrap()
    }

    fn nb(name: &str, strategy: i64) -> NewBot {
        NewBot { name: name.into(), note: String::new(), strategy_id: strategy, mode: "paper".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into() }
    }

    #[test]
    fn bots_pairs_and_the_restrict_rules() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let (p1, p2) = (make_pair(&mut s, "io:A"), make_pair(&mut s, "io:B"));
        let b = s.create_bot(&nb("b1", st.id), &[(p1, "nyse".into(), true, "{}".into()), (p2, "24x7".into(), false, r#"{"m_min":8.0}"#.into())], 10).unwrap();
        assert_eq!((b.mode.as_str(), b.desired_running, b.algo.as_str()), ("paper", false, "e1"));
        assert_eq!(s.bot_pairs(b.id).unwrap().iter().map(|p| (p.market_pair_id, p.session_kind.as_str(), p.enabled, p.overrides_json.as_str())).collect::<Vec<_>>(), vec![(p1, "nyse", true, "{}"), (p2, "24x7", false, r#"{"m_min":8.0}"#)]);
        // 名称唯一；模板不存在；匹配对不存在（整个创建回滚，不留半个 bot）
        assert!(matches!(s.create_bot(&nb("b1", st.id), &[], 11), Err(StoreError::LabelTaken(_))));
        assert!(matches!(s.create_bot(&nb("x", 9999), &[], 11), Err(StoreError::Data(_))));
        assert!(matches!(s.create_bot(&nb("y", st.id), &[(p1, "nyse".into(), true, "{}".into()), (4242, "nyse".into(), true, "{}".into())], 11), Err(StoreError::Data(_))));
        assert_eq!(s.list_bots().unwrap().len(), 1);
        // 改字段 / 整体替换匹配对
        let u = s.update_bot(b.id, &BotPatch { name: Some("b1x".into()), algo: Some("e3".into()), ..Default::default() }, 20).unwrap();
        assert_eq!((u.name.as_str(), u.algo.as_str(), u.updated_at), ("b1x", "e3", 20));
        s.set_bot_pairs(b.id, &[(p2, "24x7".into(), true, r#"{"m_min":8.0,"p_floor_bp":4.0}"#.into())]).unwrap();
        let bps = s.all_bot_pairs().unwrap();
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].overrides_json, r#"{"m_min":8.0,"p_floor_bp":4.0}"#);
        assert!(s.set_bot_pairs(b.id, &[(p1, "nyse".into(), true, "{}".into()), (777, "nyse".into(), true, "{}".into())]).is_err());
        assert_eq!(s.bot_pairs(b.id).unwrap()[0].market_pair_id, p2, "失败的替换整个回滚");
        // RESTRICT：还有 bot 用着，模板删不掉、匹配对解除不了（并且说清楚是谁在用）
        assert!(matches!(s.delete_strategy(st.id), Err(StoreError::InUse(_))));
        assert_eq!(s.bots_using_pair(p2).unwrap(), vec!["b1x".to_string()]);
        match s.delete_pair(p2) {
            Err(StoreError::InUse(m)) => assert!(m.contains("b1x"), "{m}"),
            other => panic!("{other:?}"),
        }
        // 删了 bot 才行
        assert!(s.delete_bot(b.id).unwrap() && !s.delete_bot(b.id).unwrap());
        assert!(s.delete_pair(p2).unwrap());
        assert!(s.delete_strategy(st.id).unwrap());
    }

    #[test]
    fn claims_are_atomic_all_or_nothing_and_cleared_on_boot() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let (p1, p2, p3) = (make_pair(&mut s, "io:A"), make_pair(&mut s, "io:B"), make_pair(&mut s, "io:C"));
        let (a, b) = (s.create_bot(&nb("a", st.id), &[], 1).unwrap().id, s.create_bot(&nb("b", st.id), &[], 1).unwrap().id);
        assert!(s.claim_pairs(a, &[p1, p2]).unwrap().is_empty());
        // b 想要 p2 + p3：p2 被 a 占着 → 冲突，并且 p3 也**没有**被占（全有或全无）
        assert_eq!(s.claim_pairs(b, &[p2, p3]).unwrap(), vec![(p2, a)]);
        assert_eq!(s.pair_claims().unwrap(), vec![(p1, a), (p2, a)]);
        // 同一个 bot 重复认领自己的不算冲突（重启 / 重复点击）
        assert!(s.claim_pairs(a, &[p1]).unwrap().is_empty());
        // a 停止后释放，b 才能拿
        s.release_claims(a).unwrap();
        assert!(s.claim_pairs(b, &[p2, p3]).unwrap().is_empty());
        // 进程重启：全部作废
        s.clear_claims().unwrap();
        assert!(s.pair_claims().unwrap().is_empty());
    }

    #[test]
    fn events_use_an_id_cursor_and_prune_by_age() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let b = s.create_bot(&nb("a", st.id), &[], 1).unwrap().id;
        let ev = |ts: i64, kind: &str| NewBotEvent { bot_id: b, ts, kind: kind.into(), level: "info".into(), json: format!("{{\"k\":\"{kind}\"}}") };
        s.insert_bot_events(&[ev(100, "Fill"), ev(200, "LotOpened"), ev(300, "Fill"), NewBotEvent { bot_id: 9999, ..ev(1, "Fill") }]).unwrap(); // 不存在的 bot 被静默丢弃
        // 首次：最新的在前
        let newest = s.bot_events(b, None, None, 2).unwrap();
        assert_eq!(newest.iter().map(|e| e.ts).collect::<Vec<_>>(), vec![300, 200]);
        // 游标：只要比 id 更新的，升序
        let after = s.bot_events(b, Some(newest[1].id), None, 10).unwrap();
        assert_eq!(after.iter().map(|e| e.ts).collect::<Vec<_>>(), vec![300]);
        assert!(s.bot_events(b, Some(newest[0].id), None, 10).unwrap().is_empty());
        // 按类型过滤
        assert_eq!(s.bot_events(b, None, Some("Fill"), 10).unwrap().len(), 2);
        assert_eq!(s.bot_events_of_kind(b, "Fill", 150, 10).unwrap().iter().map(|e| e.ts).collect::<Vec<_>>(), vec![300]);
        // 保留期
        assert_eq!(s.prune_bot_events(250).unwrap(), 2);
        assert_eq!(s.bot_events(b, None, None, 10).unwrap().len(), 1);
        // 删 bot 带走事件
        s.delete_bot(b).unwrap();
        assert!(s.bot_events(b, None, None, 10).unwrap().is_empty());
    }

    #[test]
    fn recent_alerts_span_all_bots_newest_first_and_use_the_kind_index() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let paper = s.create_bot(&nb("纸面一号", st.id), &[], 1).unwrap().id;
        let live = s.create_bot(&NewBot { mode: "live".into(), ..nb("实盘一号", st.id) }, &[], 1).unwrap().id;
        let ev = |bot_id: i64, ts: i64, kind: &str, level: &str| NewBotEvent { bot_id, ts, kind: kind.into(), level: level.into(), json: format!("{{\"{kind}\":{{}}}}") };
        s.insert_bot_events(&[
            ev(paper, 10, "Fill", "info"),
            ev(paper, 20, "Alert", "alert"),
            ev(paper, 30, "Alert", "warn"), // P2：不算告警
            ev(live, 40, "GuardFreeze", "alert"),
            ev(paper, 50, "Risk", "warn"),
            ev(live, 60, "Alert", "alert"),
        ])
        .unwrap();
        let a = s.recent_alert_events(10).unwrap();
        assert_eq!(a.iter().map(|x| (x.event.ts, x.bot_name.as_str(), x.live, x.event.kind.as_str())).collect::<Vec<_>>(), vec![(60, "实盘一号", true, "Alert"), (40, "实盘一号", true, "GuardFreeze"), (20, "纸面一号", false, "Alert")]);
        assert_eq!(s.recent_alert_events(1).unwrap().len(), 1);
        // 查询里写死的类型和导出的常量是同一份
        for k in ALERT_EVENT_KINDS {
            assert!(a.iter().any(|x| x.event.kind == k));
        }
        // 事件表里绝大多数是普通事件：这个查询必须走 (bot_id, kind, ts) 索引，不能扫全表
        let plan: Vec<String> = s
            .conn
            .prepare("EXPLAIN QUERY PLAN SELECT e.id FROM bots b CROSS JOIN bot_events e WHERE e.bot_id = b.id AND e.kind IN ('Alert', 'GuardFreeze') AND e.level = 'alert' ORDER BY e.id DESC LIMIT 5")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(plan.iter().any(|l| l.contains("idx_bot_events_kind")), "{plan:?}");
        // 删掉 Bot，它的告警跟着消失
        s.delete_bot(live).unwrap();
        assert_eq!(s.recent_alert_events(10).unwrap().len(), 1);
    }

    #[test]
    fn risk_settings_are_versioned_and_kill_level_persists() {
        let mut s = Store::open_memory().unwrap();
        assert!(s.get_risk_settings().unwrap().is_none());
        assert!(matches!(s.set_kill_level(1, 1), Err(StoreError::NotFound)), "还没有设置行时不能设 kill");
        let a = s.init_risk_settings(r#"{"max":1}"#, 100).unwrap();
        assert_eq!((a.version, a.kill_level), (1, 0));
        // 再次初始化不覆盖已有设置
        let again = s.init_risk_settings(r#"{"max":999}"#, 200).unwrap();
        assert_eq!((again.limits_json.as_str(), again.version), (r#"{"max":1}"#, 1));
        // 应用：版本号对 → v2；过期 → VersionConflict
        let b = s.apply_risk_limits(1, r#"{"max":2}"#, r#"[{"path":"x"}]"#, "owner", "收紧", 300).unwrap();
        assert_eq!((b.version, b.limits_json.as_str()), (2, r#"{"max":2}"#));
        match s.apply_risk_limits(1, r#"{"max":3}"#, "[]", "owner", "", 400) {
            Err(StoreError::VersionConflict { current }) => assert_eq!(current, 2),
            other => panic!("{other:?}"),
        }
        let h = s.risk_history(10).unwrap();
        assert_eq!(h.iter().map(|x| (x.version, x.actor.as_str())).collect::<Vec<_>>(), vec![(2, "owner"), (1, "system")]);
        assert_eq!(s.risk_history_at(1).unwrap().unwrap().snapshot_json, r#"{"max":1}"#);
        // kill 等级持久化，且夹在 0..=4
        s.set_kill_level(3, 500).unwrap();
        assert_eq!(s.get_risk_settings().unwrap().unwrap().kill_level, 3);
        s.set_kill_level(99, 501).unwrap();
        assert_eq!(s.get_risk_settings().unwrap().unwrap().kill_level, 4);
        s.set_kill_level(0, 502).unwrap();
        assert_eq!(s.get_risk_settings().unwrap().unwrap().kill_level, 0);
    }

    #[test]
    fn disabled_pairs_are_listed_and_follow_the_pair() {
        let mut s = Store::open_memory().unwrap();
        let p = make_pair(&mut s, "io:A");
        s.set_pair_disabled(p, true, "手工停用", 1).unwrap();
        assert_eq!(s.list_pair_states().unwrap().iter().map(|x| (x.market_pair_id, x.reason.as_str())).collect::<Vec<_>>(), vec![(p, "手工停用")]);
        s.set_pair_disabled(p, false, "", 2).unwrap();
        assert!(s.list_pair_states().unwrap().is_empty(), "只列停用中的");
        assert!(matches!(s.set_pair_disabled(777, true, "", 3), Err(StoreError::NotFound)));
        // 匹配对删除时状态行一起走（CASCADE）
        s.set_pair_disabled(p, true, "x", 4).unwrap();
        assert!(s.delete_pair(p).unwrap());
        assert!(s.list_pair_states().unwrap().is_empty());
    }
}
