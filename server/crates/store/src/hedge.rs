//! 跨所对冲策略的持久化（迁移 v8）。
//!
//! - 模板有了「类型」：`spread`（价差套利，原来的）/ `hedge`（跨所对冲）。旧模板一律是 `spread`；
//! - Bot 多了一份对冲配置（`bots.hedge_cfg_json`，空串 = 不是对冲 Bot），就是创建时填的那几项：
//!   标的之外的持有 / 等待时间范围、杠杆、爆仓距离阈值、每腿最大名义额、随机种子；
//! - 每一轮结束写一行 `hedge_rounds`（标的、方向、成交量、手续费、资金费、净盈亏、结束原因 + 完整 JSON），
//!   详情页的历史轮次和汇总从这里读。纸面重启不恢复进行中的轮次（模拟持仓本来就不跨重启）。

use crate::{Result, Store};
use rusqlite::{params, Row};
use serde::Serialize;

pub(crate) const SCHEMA_V8: &str = "
ALTER TABLE strategies ADD COLUMN kind TEXT NOT NULL DEFAULT 'spread' CHECK (kind IN ('spread','hedge'));
ALTER TABLE bots ADD COLUMN hedge_cfg_json TEXT NOT NULL DEFAULT '';
CREATE TABLE hedge_rounds (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  bot_id        INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  round_no      INTEGER NOT NULL,
  symbol        TEXT NOT NULL,
  dir           TEXT NOT NULL,
  started_at    INTEGER NOT NULL,
  ended_at      INTEGER NOT NULL,
  end_reason    TEXT NOT NULL,
  volume_usd    REAL NOT NULL,
  fees_usd      REAL NOT NULL,
  funding_usd   REAL NOT NULL,
  net_usd       REAL NOT NULL,
  json          TEXT NOT NULL
);
CREATE INDEX idx_hedge_rounds_bot ON hedge_rounds(bot_id, id);
";

/// 一轮结束时写入的一行
#[derive(Debug, Clone, PartialEq)]
pub struct NewHedgeRound {
    pub bot_id: i64,
    pub round_no: i64,
    pub symbol: String,
    pub dir: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub end_reason: String,
    pub volume_usd: f64,
    pub fees_usd: f64,
    pub funding_usd: f64,
    pub net_usd: f64,
    /// 完整的轮次记录（交易核心的 `RoundRecord`）
    pub json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HedgeRoundRow {
    pub id: i64,
    pub bot_id: i64,
    pub round_no: i64,
    pub symbol: String,
    pub dir: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub end_reason: String,
    pub volume_usd: f64,
    pub fees_usd: f64,
    pub funding_usd: f64,
    pub net_usd: f64,
    /// 接口层解析后输出
    #[serde(skip_serializing)]
    pub json: String,
}

/// 一个 Bot 全部已结束轮次的合计
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct HedgeRoundTotals {
    pub rounds: i64,
    pub volume_usd: f64,
    pub fees_usd: f64,
    pub funding_usd: f64,
    pub net_usd: f64,
}

const ROUND_COLS: &str = "id, bot_id, round_no, symbol, dir, started_at, ended_at, end_reason, volume_usd, fees_usd, funding_usd, net_usd, json";

fn round_of(r: &Row<'_>) -> rusqlite::Result<HedgeRoundRow> {
    Ok(HedgeRoundRow {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        round_no: r.get(2)?,
        symbol: r.get(3)?,
        dir: r.get(4)?,
        started_at: r.get(5)?,
        ended_at: r.get(6)?,
        end_reason: r.get(7)?,
        volume_usd: r.get(8)?,
        fees_usd: r.get(9)?,
        funding_usd: r.get(10)?,
        net_usd: r.get(11)?,
        json: r.get(12)?,
    })
}

impl Store {
    pub fn insert_hedge_round(&self, r: &NewHedgeRound) -> Result<i64> {
        let inserted = self.conn.execute(
            "INSERT INTO hedge_rounds (bot_id, round_no, symbol, dir, started_at, ended_at, end_reason, volume_usd, fees_usd, funding_usd, net_usd, json)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
             WHERE NOT EXISTS (SELECT 1 FROM hedge_rounds WHERE bot_id=?1 AND round_no=?2)",
            params![r.bot_id, r.round_no, r.symbol, r.dir, r.started_at, r.ended_at, r.end_reason, r.volume_usd, r.fees_usd, r.funding_usd, r.net_usd, r.json],
        )?;
        if inserted > 0 { Ok(self.conn.last_insert_rowid()) }
        else { Ok(self.conn.query_row("SELECT id FROM hedge_rounds WHERE bot_id=?1 AND round_no=?2", params![r.bot_id, r.round_no], |row| row.get(0))?) }
    }

    /// 最近的轮次（新的在前）
    pub fn hedge_rounds(&self, bot_id: i64, limit: usize) -> Result<Vec<HedgeRoundRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {ROUND_COLS} FROM hedge_rounds WHERE bot_id=?1 ORDER BY id DESC LIMIT ?2"))?;
        let rows = st.query_map(params![bot_id, limit as i64], round_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn hedge_round_totals(&self, bot_id: i64) -> Result<HedgeRoundTotals> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(volume_usd),0), COALESCE(SUM(fees_usd),0), COALESCE(SUM(funding_usd),0), COALESCE(SUM(net_usd),0) FROM hedge_rounds WHERE bot_id=?1",
            params![bot_id],
            |r| Ok(HedgeRoundTotals { rounds: r.get(0)?, volume_usd: r.get(1)?, fees_usd: r.get(2)?, funding_usd: r.get(3)?, net_usd: r.get(4)? }),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use crate::{NewBot, Store};

    use super::*;

    fn round(bot_id: i64, no: i64, net: f64) -> NewHedgeRound {
        NewHedgeRound { bot_id, round_no: no, symbol: "SNDK".into(), dir: "plus".into(), started_at: no * 10, ended_at: no * 10 + 5, end_reason: "到点".into(), volume_usd: 2000.0, fees_usd: 0.4, funding_usd: 0.1, net_usd: net, json: "{}".into() }
    }

    #[test]
    fn kinds_default_to_spread_and_rounds_roll_up_per_bot() {
        let mut s = Store::open_memory().unwrap();
        let spread = s.create_strategy("老模板", "", "{}", "o", "", 1).unwrap();
        assert_eq!(spread.kind, "spread");
        let hedge = s.create_strategy_kind("对冲", "", "{}", "hedge", "o", "", 1).unwrap();
        assert_eq!(hedge.kind, "hedge");
        assert!(s.create_strategy_kind("坏", "", "{}", "other", "o", "", 1).is_err(), "类型只有 spread / hedge");
        let nb = NewBot { name: "对冲一号".into(), note: String::new(), strategy_id: hedge.id, mode: "paper".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into(), hedge_cfg_json: r#"{"leverage":5}"#.into() };
        let b = s.create_bot(&nb, &[], 1).unwrap();
        assert_eq!(b.hedge_cfg_json, r#"{"leverage":5}"#);
        let other = s.create_bot(&NewBot { name: "别的".into(), hedge_cfg_json: String::new(), ..nb }, &[], 1).unwrap();
        let first_id = s.insert_hedge_round(&round(b.id, 1, -0.5)).unwrap();
        assert_eq!(s.insert_hedge_round(&round(b.id, 1, -0.5)).unwrap(), first_id, "重启后同一轮重复落库不能把盈亏算两次");
        s.insert_hedge_round(&round(b.id, 2, 0.2)).unwrap();
        s.insert_hedge_round(&round(other.id, 1, 9.0)).unwrap();
        let rows = s.hedge_rounds(b.id, 10).unwrap();
        assert_eq!(rows.iter().map(|r| r.round_no).collect::<Vec<_>>(), vec![2, 1], "新的在前，只有这个 Bot 的");
        let t = s.hedge_round_totals(b.id).unwrap();
        assert_eq!((t.rounds, t.volume_usd), (2, 4000.0));
        assert!((t.net_usd + 0.3).abs() < 1e-9);
        assert_eq!(s.hedge_round_totals(999).unwrap(), HedgeRoundTotals::default());
        // 删 Bot 连带删它的轮次
        s.delete_bot(b.id).unwrap();
        assert!(s.hedge_rounds(b.id, 10).unwrap().is_empty());
    }
}
