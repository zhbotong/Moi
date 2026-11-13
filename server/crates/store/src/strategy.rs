//! 策略的持久化：策略模板（含版本与变更历史）、模板的观察对、价差 bar、估计器状态（迁移 v3）。
//!
//! 约定：
//! - 模板的参数整份存在 `strategies.params_json`，`version` 是乐观并发的版本号：
//!   应用变更是一条 `UPDATE … WHERE id = ? AND version = ?`，影响 0 行就说明有人先改了（`VersionConflict`）；
//! - 每个版本在 `strategy_param_history` 里留一份**完整快照**，所以“恢复到某个版本”和回测复现都不依赖
//!   “把变更一条条倒推回去”；
//! - 价差 bar 与估计器状态是按**匹配对**记的（不按 bot），多个模板 / bot 观察同一个对时写的是同一行，
//!   用 `INSERT OR REPLACE`，互不冲突；
//! - 匹配对被模板观察时不能删（`ON DELETE RESTRICT`），先取消观察。

use crate::catalog::is_fk;
use crate::{Result, Store, StoreError};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;

pub(crate) const SCHEMA_V3: &str = "
CREATE TABLE strategies (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  name        TEXT NOT NULL UNIQUE,
  note        TEXT NOT NULL DEFAULT '',
  params_json TEXT NOT NULL,
  version     INTEGER NOT NULL DEFAULT 1,
  archived    INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE TABLE strategy_param_history (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  strategy_id   INTEGER NOT NULL REFERENCES strategies(id) ON DELETE CASCADE,
  version       INTEGER NOT NULL,
  ts            INTEGER NOT NULL,
  actor         TEXT NOT NULL,
  note          TEXT NOT NULL DEFAULT '',
  changes_json  TEXT NOT NULL,
  snapshot_json TEXT NOT NULL,
  UNIQUE (strategy_id, version)
);
CREATE TABLE strategy_watch (
  strategy_id    INTEGER NOT NULL REFERENCES strategies(id) ON DELETE CASCADE,
  market_pair_id INTEGER NOT NULL REFERENCES market_pairs(id) ON DELETE RESTRICT,
  session_kind   TEXT NOT NULL CHECK (session_kind IN ('nyse','24x7')),
  position       INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (strategy_id, market_pair_id)
);
CREATE INDEX idx_watch_pair ON strategy_watch(market_pair_id);
CREATE TABLE spread_bars (
  market_pair_id INTEGER NOT NULL REFERENCES market_pairs(id) ON DELETE CASCADE,
  ts_bucket      INTEGER NOT NULL,  -- Unix 毫秒（5 秒一格）
  x_mid_bp       REAL,
  mu_bp          REAL NOT NULL,
  sigma_bp       REAL NOT NULL,
  e_plus_bp      REAL,
  e_minus_bp     REAL,
  m_plus_bp      REAL,
  m_minus_bp     REAL,
  thr_plus_bp    REAL,
  thr_minus_bp   REAL,
  a_spread_bp    REAL,
  b_spread_bp    REAL,
  fund_a_bp_h    REAL,
  fund_b_bp_h    REAL,
  session        TEXT NOT NULL,
  PRIMARY KEY (market_pair_id, ts_bucket)
) WITHOUT ROWID;
CREATE TABLE estimator_state (
  scope          TEXT NOT NULL,
  scope_id       INTEGER NOT NULL,
  market_pair_id INTEGER NOT NULL REFERENCES market_pairs(id) ON DELETE CASCADE,
  ts             INTEGER NOT NULL,
  json           TEXT NOT NULL,
  params_hash    TEXT NOT NULL,
  PRIMARY KEY (scope, scope_id, market_pair_id)
);
";

// ---------------------------------------------------------------- 策略模板

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StrategyRow {
    pub id: i64,
    pub name: String,
    pub note: String,
    /// 完整的参数集（JSON）。接口层解析后再输出，不重复输出原始文本
    #[serde(skip_serializing)]
    pub params_json: String,
    pub version: i64,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// `spread`（价差套利）/ `hedge`（跨所对冲），创建后不能改
    pub kind: String,
}

const STRATEGY_COLS: &str = "id, name, note, params_json, version, archived, created_at, updated_at, kind";

fn strategy_of(r: &Row<'_>) -> rusqlite::Result<StrategyRow> {
    Ok(StrategyRow {
        id: r.get(0)?,
        name: r.get(1)?,
        note: r.get(2)?,
        params_json: r.get(3)?,
        version: r.get(4)?,
        archived: r.get::<_, i64>(5)? != 0,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        kind: r.get(8)?,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryRow {
    pub id: i64,
    pub strategy_id: i64,
    pub version: i64,
    pub ts: i64,
    pub actor: String,
    pub note: String,
    /// 这个版本相对上一个版本改了什么（JSON 数组）；接口层解析后输出
    #[serde(skip_serializing)]
    pub changes_json: String,
    /// 这个版本的完整参数快照
    #[serde(skip_serializing)]
    pub snapshot_json: String,
}

const HISTORY_COLS: &str = "id, strategy_id, version, ts, actor, note, changes_json, snapshot_json";

fn history_of(r: &Row<'_>) -> rusqlite::Result<HistoryRow> {
    Ok(HistoryRow { id: r.get(0)?, strategy_id: r.get(1)?, version: r.get(2)?, ts: r.get(3)?, actor: r.get(4)?, note: r.get(5)?, changes_json: r.get(6)?, snapshot_json: r.get(7)? })
}

/// 模板观察的一个匹配对
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WatchRow {
    pub strategy_id: i64,
    pub market_pair_id: i64,
    /// `nyse` / `24x7`
    pub session_kind: String,
    pub position: i64,
}

/// 价差 bar（5 秒聚合，字段与引擎的 `Bar` 一一对应，`pair` 换成匹配对 id）
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BarRow {
    pub market_pair_id: i64,
    pub ts_bucket: i64,
    pub x_mid_bp: Option<f64>,
    pub mu_bp: f64,
    pub sigma_bp: f64,
    pub e_plus_bp: Option<f64>,
    pub e_minus_bp: Option<f64>,
    pub m_plus_bp: Option<f64>,
    pub m_minus_bp: Option<f64>,
    pub thr_plus_bp: Option<f64>,
    pub thr_minus_bp: Option<f64>,
    pub a_spread_bp: Option<f64>,
    pub b_spread_bp: Option<f64>,
    pub fund_a_bp_h: Option<f64>,
    pub fund_b_bp_h: Option<f64>,
    pub session: String,
}

fn bar_of(r: &Row<'_>) -> rusqlite::Result<BarRow> {
    Ok(BarRow {
        market_pair_id: r.get(0)?,
        ts_bucket: r.get(1)?,
        x_mid_bp: r.get(2)?,
        mu_bp: r.get(3)?,
        sigma_bp: r.get(4)?,
        e_plus_bp: r.get(5)?,
        e_minus_bp: r.get(6)?,
        m_plus_bp: r.get(7)?,
        m_minus_bp: r.get(8)?,
        thr_plus_bp: r.get(9)?,
        thr_minus_bp: r.get(10)?,
        a_spread_bp: r.get(11)?,
        b_spread_bp: r.get(12)?,
        fund_a_bp_h: r.get(13)?,
        fund_b_bp_h: r.get(14)?,
        session: r.get(15)?,
    })
}

fn is_name_taken(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation && f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
}

impl Store {
    // ------------------------------------------------------------ 模板

    /// 新建模板（版本 1），并留下版本 1 的历史快照。`changes_json` 是创建原因的描述（复制自哪个模板等）。
    pub fn create_strategy(&mut self, name: &str, note: &str, params_json: &str, actor: &str, history_note: &str, now_ms: i64) -> Result<StrategyRow> {
        self.create_strategy_kind(name, note, params_json, "spread", actor, history_note, now_ms)
    }

    /// 新建指定类型（`spread` / `hedge`）的模板。类型不对 → `Data`
    #[allow(clippy::too_many_arguments)]
    pub fn create_strategy_kind(&mut self, name: &str, note: &str, params_json: &str, kind: &str, actor: &str, history_note: &str, now_ms: i64) -> Result<StrategyRow> {
        if !matches!(kind, "spread" | "hedge") {
            return Err(StoreError::Data(format!("未知的策略类型「{kind}」")));
        }
        let tx = self.conn.transaction()?;
        let ins = tx.execute(
            "INSERT INTO strategies (name, note, params_json, version, archived, created_at, updated_at, kind) VALUES (?1, ?2, ?3, 1, 0, ?4, ?4, ?5)",
            params![name, note, params_json, now_ms, kind],
        );
        match ins {
            Ok(_) => {}
            Err(e) if is_name_taken(&e) => return Err(StoreError::LabelTaken(name.to_string())),
            Err(e) => return Err(e.into()),
        }
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO strategy_param_history (strategy_id, version, ts, actor, note, changes_json, snapshot_json) VALUES (?1, 1, ?2, ?3, ?4, '[]', ?5)",
            params![id, now_ms, actor, history_note, params_json],
        )?;
        let row = tx.query_row(&format!("SELECT {STRATEGY_COLS} FROM strategies WHERE id=?1"), params![id], strategy_of)?;
        tx.commit()?;
        Ok(row)
    }

    pub fn list_strategies(&self, include_archived: bool) -> Result<Vec<StrategyRow>> {
        let sql = format!("SELECT {STRATEGY_COLS} FROM strategies {} ORDER BY archived, id", if include_archived { "" } else { "WHERE archived = 0" });
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map([], strategy_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_strategy(&self, id: i64) -> Result<Option<StrategyRow>> {
        Ok(self.conn.query_row(&format!("SELECT {STRATEGY_COLS} FROM strategies WHERE id=?1"), params![id], strategy_of).optional()?)
    }

    /// 改名 / 备注 / 归档（不动参数，也不产生版本）
    pub fn update_strategy_meta(&self, id: i64, name: Option<&str>, note: Option<&str>, archived: Option<bool>, now_ms: i64) -> Result<StrategyRow> {
        if self.get_strategy(id)?.is_none() {
            return Err(StoreError::NotFound);
        }
        let res = self.conn.execute(
            "UPDATE strategies SET name = COALESCE(?2, name), note = COALESCE(?3, note), archived = COALESCE(?4, archived), updated_at = ?5 WHERE id = ?1",
            params![id, name, note, archived.map(|b| b as i64), now_ms],
        );
        match res {
            Ok(_) => {}
            Err(e) if is_name_taken(&e) => return Err(StoreError::LabelTaken(name.unwrap_or_default().to_string())),
            Err(e) => return Err(e.into()),
        }
        self.get_strategy(id)?.ok_or(StoreError::NotFound)
    }

    /// 删除模板（连同它的历史和观察对）。还有 bot 在用它时，由 bot 表的外键拒绝（`InUse`）。
    pub fn delete_strategy(&self, id: i64) -> Result<bool> {
        match self.conn.execute("DELETE FROM strategies WHERE id=?1", params![id]) {
            Ok(n) => Ok(n > 0),
            Err(e) if is_fk(&e) => Err(StoreError::InUse("还有 Bot 在使用这个策略模板，先删除或改用别的模板".into())),
            Err(e) => Err(e.into()),
        }
    }

    /// 应用一个新版本的参数。`expect_version` 必须等于当前版本，否则 `VersionConflict`。
    /// `changes_json` 是这次变更的明细，`params_json` 是应用后的完整参数集。
    pub fn apply_strategy_params(&mut self, id: i64, expect_version: i64, params_json: &str, changes_json: &str, actor: &str, note: &str, now_ms: i64) -> Result<StrategyRow> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE strategies SET params_json = ?3, version = version + 1, updated_at = ?4 WHERE id = ?1 AND version = ?2",
            params![id, expect_version, params_json, now_ms],
        )?;
        if n == 0 {
            let cur: Option<i64> = tx.query_row("SELECT version FROM strategies WHERE id=?1", params![id], |r| r.get(0)).optional()?;
            return Err(match cur {
                None => StoreError::NotFound,
                Some(current) => StoreError::VersionConflict { current },
            });
        }
        tx.execute(
            "INSERT INTO strategy_param_history (strategy_id, version, ts, actor, note, changes_json, snapshot_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, expect_version + 1, now_ms, actor, note, changes_json, params_json],
        )?;
        let row = tx.query_row(&format!("SELECT {STRATEGY_COLS} FROM strategies WHERE id=?1"), params![id], strategy_of)?;
        tx.commit()?;
        Ok(row)
    }

    /// 历史（新的在前）
    pub fn strategy_history(&self, id: i64, limit: usize) -> Result<Vec<HistoryRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {HISTORY_COLS} FROM strategy_param_history WHERE strategy_id=?1 ORDER BY version DESC LIMIT ?2"))?;
        let rows = st.query_map(params![id, limit as i64], history_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn strategy_history_at(&self, id: i64, version: i64) -> Result<Option<HistoryRow>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {HISTORY_COLS} FROM strategy_param_history WHERE strategy_id=?1 AND version=?2"), params![id, version], history_of)
            .optional()?)
    }

    // ------------------------------------------------------------ 观察对

    pub fn strategy_watch(&self, strategy_id: i64) -> Result<Vec<WatchRow>> {
        let mut st = self.conn.prepare("SELECT strategy_id, market_pair_id, session_kind, position FROM strategy_watch WHERE strategy_id=?1 ORDER BY position, market_pair_id")?;
        let rows = st
            .query_map(params![strategy_id], |r| Ok(WatchRow { strategy_id: r.get(0)?, market_pair_id: r.get(1)?, session_kind: r.get(2)?, position: r.get(3)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 整体替换模板的观察对（一个事务）。`items` = (匹配对 id, 时段类型)。
    pub fn set_strategy_watch(&mut self, strategy_id: i64, items: &[(i64, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        let exists: bool = tx.query_row("SELECT 1 FROM strategies WHERE id=?1", params![strategy_id], |_| Ok(true)).optional()?.unwrap_or(false);
        if !exists {
            return Err(StoreError::NotFound);
        }
        tx.execute("DELETE FROM strategy_watch WHERE strategy_id=?1", params![strategy_id])?;
        for (pos, (pair_id, kind)) in items.iter().enumerate() {
            match tx.execute("INSERT INTO strategy_watch (strategy_id, market_pair_id, session_kind, position) VALUES (?1, ?2, ?3, ?4)", params![strategy_id, pair_id, kind, pos as i64]) {
                Ok(_) => {}
                Err(e) if is_fk(&e) => return Err(StoreError::Data(format!("匹配对 {pair_id} 不存在"))),
                Err(e) => return Err(e.into()),
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 观察着某个匹配对的模板名（删匹配对前给人看原因）
    pub fn strategies_watching(&self, market_pair_id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT s.name FROM strategy_watch w JOIN strategies s ON s.id = w.strategy_id WHERE w.market_pair_id=?1 ORDER BY s.name")?;
        let rows = st.query_map(params![market_pair_id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------ 价差 bar

    pub fn put_spread_bars(&mut self, bars: &[BarRow]) -> Result<()> {
        if bars.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO spread_bars (market_pair_id, ts_bucket, x_mid_bp, mu_bp, sigma_bp, e_plus_bp, e_minus_bp, m_plus_bp, m_minus_bp, thr_plus_bp, thr_minus_bp, a_spread_bp, b_spread_bp, fund_a_bp_h, fund_b_bp_h, session)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            )?;
            for b in bars {
                match st.execute(params![
                    b.market_pair_id, b.ts_bucket, b.x_mid_bp, b.mu_bp, b.sigma_bp, b.e_plus_bp, b.e_minus_bp, b.m_plus_bp, b.m_minus_bp, b.thr_plus_bp, b.thr_minus_bp, b.a_spread_bp, b.b_spread_bp,
                    b.fund_a_bp_h, b.fund_b_bp_h, b.session
                ]) {
                    Ok(_) => {}
                    // 匹配对在 bar 落库前被删了：这批里别的对照常写
                    Err(e) if is_fk(&e) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 一个对在 `[from, to]`（毫秒）内的 bar，最多 `max_points` 个：超过就按时间桶求平均。
    pub fn spread_bars(&self, market_pair_id: i64, from_ms: i64, to_ms: i64, max_points: usize) -> Result<Vec<BarRow>> {
        let max_points = max_points.clamp(10, 5000) as i64;
        let span = (to_ms - from_ms).max(1);
        // 每个桶至少 5 秒（bar 本身的粒度），并取 5 秒的整数倍
        let width = (((span + max_points - 1) / max_points + 4999) / 5000).max(1) * 5000;
        let mut st = self.conn.prepare(
            "SELECT ?1, MIN(ts_bucket), AVG(x_mid_bp), AVG(mu_bp), AVG(sigma_bp), AVG(e_plus_bp), AVG(e_minus_bp), AVG(m_plus_bp), AVG(m_minus_bp), AVG(thr_plus_bp), AVG(thr_minus_bp),
                    AVG(a_spread_bp), AVG(b_spread_bp), AVG(fund_a_bp_h), AVG(fund_b_bp_h), MAX(session)
             FROM spread_bars WHERE market_pair_id = ?1 AND ts_bucket BETWEEN ?2 AND ?3
             GROUP BY (ts_bucket - ?2) / ?4 ORDER BY 2",
        )?;
        let rows = st.query_map(params![market_pair_id, from_ms, to_ms, width], bar_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 删除 `before_ms` 之前的 bar（保留期清理），返回删除的行数
    pub fn prune_spread_bars(&self, before_ms: i64) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM spread_bars WHERE ts_bucket < ?1", params![before_ms])?)
    }

    // ------------------------------------------------------------ 估计器状态

    pub fn put_estimator_state(&self, scope: &str, scope_id: i64, market_pair_id: i64, ts_ms: i64, json: &str, params_hash: &str) -> Result<()> {
        match self.conn.execute(
            "INSERT OR REPLACE INTO estimator_state (scope, scope_id, market_pair_id, ts, json, params_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![scope, scope_id, market_pair_id, ts_ms, json, params_hash],
        ) {
            Ok(_) => Ok(()),
            Err(e) if is_fk(&e) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// 取估计器状态：只有没过期（`max_age_ms` 内）且估计器参数哈希一致才返回——参数变了，旧状态就不能用了。
    pub fn get_estimator_state(&self, scope: &str, scope_id: i64, market_pair_id: i64, params_hash: &str, now_ms: i64, max_age_ms: i64) -> Result<Option<String>> {
        let row: Option<(i64, String, String)> = self
            .conn
            .query_row("SELECT ts, json, params_hash FROM estimator_state WHERE scope=?1 AND scope_id=?2 AND market_pair_id=?3", params![scope, scope_id, market_pair_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        Ok(row.filter(|(ts, _, h)| now_ms - ts <= max_age_ms && h == params_hash).map(|(_, j, _)| j))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{NewMarket, NewPair, NewSource};

    fn bar(pair: i64, ts: i64, x: f64) -> BarRow {
        BarRow {
            market_pair_id: pair, ts_bucket: ts, x_mid_bp: Some(x), mu_bp: 1.0, sigma_bp: 2.0, e_plus_bp: Some(x + 1.0), e_minus_bp: None, m_plus_bp: None, m_minus_bp: None, thr_plus_bp: Some(10.0),
            thr_minus_bp: None, a_spread_bp: None, b_spread_bp: None, fund_a_bp_h: None, fund_b_bp_h: None, session: "RTH".into(),
        }
    }

    /// 造一个真实存在的匹配对（外键需要它）
    fn make_pair(s: &mut Store, hl_coin: &str) -> i64 {
        let src = |ex: &str, url: &str| NewSource { exchange: ex.into(), network: "n".into(), rest_url: url.into(), dex: String::new(), label: format!("{ex}-{hl_coin}"), origin: "manual".into() };
        let hl = s.upsert_source(&src("hyperliquid", &format!("https://hl/{hl_coin}")), 1).unwrap().0;
        let lt = s.upsert_source(&src("lighter", &format!("https://lt/{hl_coin}")), 1).unwrap().0;
        let mk = |ext: &str| NewMarket {
            ext_id: ext.into(), symbol: ext.into(), base: "NVDA".into(), status: "active".into(), size_decimals: 3, price_decimals: Some(2), min_base: Some(0.04), min_quote: Some(10.0), max_leverage: Some(20.0),
            mark_px: Some(100.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: "{}".into(),
        };
        s.replace_markets(hl, &[mk(hl_coin)], 2).unwrap();
        s.replace_markets(lt, &[mk("15")], 2).unwrap();
        let hm = s.markets_of_sources(&[hl]).unwrap()[0].id;
        let lm = s.markets_of_sources(&[lt]).unwrap()[0].id;
        s.create_pair(&NewPair { symbol: "NVDA".into(), hl_market_id: hm, lt_market_id: lm, state: "active".into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false }, 3).unwrap()
    }

    #[test]
    fn strategies_are_versioned_with_optimistic_concurrency_and_full_snapshots() {
        let mut s = Store::open_memory().unwrap();
        let a = s.create_strategy("基础", "说明", r#"{"v":1}"#, "owner", "创建", 100).unwrap();
        assert_eq!((a.version, a.archived, a.params_json.as_str()), (1, false, r#"{"v":1}"#));
        // 名称唯一
        assert!(matches!(s.create_strategy("基础", "", "{}", "owner", "", 101), Err(StoreError::LabelTaken(_))));
        // 版本号对 → 新版本，留下完整快照
        let b = s.apply_strategy_params(a.id, 1, r#"{"v":2}"#, r#"[{"path":"x"}]"#, "owner", "调高", 200).unwrap();
        assert_eq!((b.version, b.params_json.as_str(), b.updated_at), (2, r#"{"v":2}"#, 200));
        // 版本号过期 → VersionConflict，带上当前版本，数据不变
        match s.apply_strategy_params(a.id, 1, r#"{"v":3}"#, "[]", "owner", "", 300) {
            Err(StoreError::VersionConflict { current }) => assert_eq!(current, 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(s.get_strategy(a.id).unwrap().unwrap().params_json, r#"{"v":2}"#);
        assert!(matches!(s.apply_strategy_params(9999, 1, "{}", "[]", "o", "", 1), Err(StoreError::NotFound)));
        // 历史：新的在前，每个版本都有快照
        let h = s.strategy_history(a.id, 10).unwrap();
        assert_eq!(h.iter().map(|x| x.version).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!((h[0].actor.as_str(), h[0].note.as_str(), h[0].changes_json.as_str(), h[0].snapshot_json.as_str()), ("owner", "调高", r#"[{"path":"x"}]"#, r#"{"v":2}"#));
        assert_eq!(s.strategy_history_at(a.id, 1).unwrap().unwrap().snapshot_json, r#"{"v":1}"#);
        assert!(s.strategy_history_at(a.id, 7).unwrap().is_none());
        // 元信息：改名 / 归档不产生版本
        let c = s.update_strategy_meta(a.id, Some("基础 v2"), None, Some(true), 400).unwrap();
        assert_eq!((c.name.as_str(), c.archived, c.version), ("基础 v2", true, 2));
        assert!(s.list_strategies(false).unwrap().is_empty());
        assert_eq!(s.list_strategies(true).unwrap().len(), 1);
        // 删除连同历史
        assert!(s.delete_strategy(a.id).unwrap());
        assert!(s.strategy_history(a.id, 10).unwrap().is_empty());
        assert!(!s.delete_strategy(a.id).unwrap());
    }

    #[test]
    fn watch_set_is_replaced_atomically_and_blocks_pair_deletion() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let p1 = make_pair(&mut s, "io:NVDA");
        let p2 = make_pair(&mut s, "io:AAPL");
        s.set_strategy_watch(st.id, &[(p1, "nyse".into()), (p2, "24x7".into())]).unwrap();
        let w = s.strategy_watch(st.id).unwrap();
        assert_eq!(w.iter().map(|x| (x.market_pair_id, x.session_kind.as_str(), x.position)).collect::<Vec<_>>(), vec![(p1, "nyse", 0), (p2, "24x7", 1)]);
        assert_eq!(s.strategies_watching(p1).unwrap(), vec!["t".to_string()]);
        // 整体替换
        s.set_strategy_watch(st.id, &[(p2, "nyse".into())]).unwrap();
        assert_eq!(s.strategy_watch(st.id).unwrap().len(), 1);
        // 不存在的对：整个替换回滚，旧的观察对还在
        assert!(s.set_strategy_watch(st.id, &[(p1, "nyse".into()), (424242, "nyse".into())]).is_err());
        assert_eq!(s.strategy_watch(st.id).unwrap()[0].market_pair_id, p2);
        // 被观察的匹配对删不掉（RESTRICT），取消观察后才行
        assert!(s.delete_pair(p2).is_err());
        s.set_strategy_watch(st.id, &[]).unwrap();
        assert!(s.delete_pair(p2).unwrap());
        // 时段类型只能是 nyse / 24x7
        assert!(s.set_strategy_watch(st.id, &[(p1, "crypto".into())]).is_err());
        // 不存在的模板
        assert!(matches!(s.set_strategy_watch(777, &[]), Err(StoreError::NotFound)));
    }

    #[test]
    fn bars_upsert_and_downsample_by_time_bucket() {
        let mut s = Store::open_memory().unwrap();
        let p = make_pair(&mut s, "io:NVDA");
        // 60 个 5 秒 bar（5 分钟），x 从 0 到 59
        let bars: Vec<_> = (0..60).map(|i| bar(p, 1_000_000 + i * 5000, i as f64)).collect();
        s.put_spread_bars(&bars).unwrap();
        // 重复写同一个 bucket 是覆盖（多个模板观察同一个对）
        s.put_spread_bars(&[bar(p, 1_000_000, 100.0)]).unwrap();
        let all = s.spread_bars(p, 1_000_000, 1_295_000, 5000).unwrap();
        assert_eq!(all.len(), 60);
        assert_eq!(all[0].x_mid_bp, Some(100.0));
        // 降采样到至多 10 点：每点是一个时间桶的平均
        let ds = s.spread_bars(p, 1_000_000, 1_295_000, 10).unwrap();
        assert!(ds.len() <= 10 && ds.len() >= 5, "{}", ds.len());
        assert!(ds.windows(2).all(|w| w[0].ts_bucket < w[1].ts_bucket));
        // 区间外没有数据
        assert!(s.spread_bars(p, 0, 999_999, 100).unwrap().is_empty());
        // 保留期清理
        assert_eq!(s.prune_spread_bars(1_150_000).unwrap(), 30);
        assert_eq!(s.spread_bars(p, 0, 9_999_999, 5000).unwrap().len(), 30);
        // 不存在的对的 bar 被静默丢弃，不影响同批其它 bar
        s.put_spread_bars(&[bar(31337, 1, 1.0), bar(p, 2_000_000, 1.0)]).unwrap();
        assert_eq!(s.spread_bars(p, 1_999_999, 2_000_001, 100).unwrap().len(), 1);
    }

    #[test]
    fn estimator_state_expires_and_requires_matching_params() {
        let mut s = Store::open_memory().unwrap();
        let p = make_pair(&mut s, "io:NVDA");
        s.put_estimator_state("strategy", 1, p, 1000, r#"{"mu":1}"#, "h1").unwrap();
        let get = |s: &Store, hash: &str, now: i64| s.get_estimator_state("strategy", 1, p, hash, now, 72 * 3_600_000).unwrap();
        assert_eq!(get(&s, "h1", 2000).as_deref(), Some(r#"{"mu":1}"#));
        assert!(get(&s, "h2", 2000).is_none(), "估计器参数变了，旧状态不能用");
        assert!(get(&s, "h1", 1000 + 73 * 3_600_000).is_none(), "超过 72 小时的状态不能用");
        assert!(s.get_estimator_state("strategy", 2, p, "h1", 2000, i64::MAX).unwrap().is_none());
        // 覆盖写
        s.put_estimator_state("strategy", 1, p, 5000, r#"{"mu":2}"#, "h1").unwrap();
        assert_eq!(get(&s, "h1", 6000).as_deref(), Some(r#"{"mu":2}"#));
        // 不存在的对：静默忽略
        s.put_estimator_state("strategy", 1, 31337, 1, "{}", "h").unwrap();
        let _ = &mut s;
    }

    #[test]
    fn migration_from_v2_keeps_the_catalog_tables() {
        // 先建一个只到 v2 的库，写入市场目录数据，再按当前程序迁移到 v3
        let dir = std::env::temp_dir().join(format!("moi-mig-{}-{}", std::process::id(), 3));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("moi.db");
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch(crate::SCHEMA_V1).unwrap();
            c.execute_batch(crate::catalog::SCHEMA_V2).unwrap();
            c.execute_batch("PRAGMA user_version = 2;").unwrap();
            c.execute("INSERT INTO market_sources (exchange, network, rest_url, dex, label, enabled, origin, created_at) VALUES ('hyperliquid','mainnet','https://hl','','HL 主网',1,'manual',1)", []).unwrap();
        }
        let mut s = Store::open(&path).unwrap();
        assert_eq!(s.list_sources().unwrap().len(), 1, "市场目录数据在迁移后还在");
        s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        drop(s);
        // 再次打开不会重复迁移，数据保留
        let s = Store::open(&path).unwrap();
        assert_eq!(s.list_strategies(true).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
