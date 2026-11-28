//! 实盘配置与实盘状态的持久化（迁移 v6）。
//!
//! - 一个实盘 Bot = **一条 lane** = 一个 Hyperliquid 账户 + 一个 Lighter 账户 + 两把 Lighter API key（开仓 / 守护）；
//! - 账户只以 id 引用（密钥在保险库里，这里一个字节的密钥都没有）；账户被实盘配置用着就删不掉；
//! - `account_seq`：每个 Lighter 账户的**意图序号高水位**。Lighter 的 `client_order_index` 里没有随机部分，
//!   序号一旦复用，上一次运行里某个订单的迟到回报会被当成新意图的成交（幽灵成交）；所以每次实盘启动都从
//!   “高水位 + 1,000,000”开始，跨重启单调递增。

use crate::{Result, Store, StoreError};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

pub(crate) const SCHEMA_V6: &str = "
CREATE TABLE bot_live (
  bot_id               INTEGER PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
  hl_account_id        INTEGER NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
  lt_account_id        INTEGER NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
  lt_tier              TEXT NOT NULL DEFAULT 'standard',
  key_open             INTEGER NOT NULL,
  key_guard            INTEGER NOT NULL,
  leverage             INTEGER NOT NULL DEFAULT 3,
  set_leverage         INTEGER NOT NULL DEFAULT 0,
  round_trips          INTEGER NOT NULL DEFAULT 0,
  live_since           INTEGER,
  probation_cleared_at INTEGER,
  updated_at           INTEGER NOT NULL
);
CREATE INDEX idx_bot_live_hl ON bot_live(hl_account_id);
CREATE INDEX idx_bot_live_lt ON bot_live(lt_account_id);
CREATE TABLE bot_lots (
  bot_id INTEGER PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
  ts     INTEGER NOT NULL,
  json   TEXT NOT NULL
);
CREATE TABLE account_seq (
  lt_account_id INTEGER PRIMARY KEY,
  hwm           INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL
);
";

/// 迁移 v12：放宽 `bots.first_leg` 约束以支持 `leg_a`/`leg_b`/`auto`；新增 `bot_live_legs` 并迁移既有 `bot_live`；
/// 泛化 `account_seq` 主键列名为 `account_id`。
pub(crate) const SCHEMA_V12: &str = "
CREATE TABLE bots_new (
  id                     INTEGER PRIMARY KEY AUTOINCREMENT,
  name                   TEXT NOT NULL UNIQUE,
  note                   TEXT NOT NULL DEFAULT '',
  strategy_id            INTEGER NOT NULL REFERENCES strategies(id) ON DELETE RESTRICT,
  mode                   TEXT NOT NULL DEFAULT 'paper' CHECK (mode IN ('paper','live')),
  desired_running        INTEGER NOT NULL DEFAULT 0,
  algo                   TEXT NOT NULL DEFAULT 'e1' CHECK (algo IN ('e1','e3')),
  first_leg              TEXT NOT NULL DEFAULT 'leg_a' CHECK (length(first_leg) > 0),
  paper_cfg_json         TEXT NOT NULL DEFAULT '{}',
  created_at             INTEGER NOT NULL,
  updated_at             INTEGER NOT NULL,
  sizing_json            TEXT NOT NULL DEFAULT ''
);
INSERT INTO bots_new SELECT id, name, note, strategy_id, mode, desired_running, algo, first_leg, paper_cfg_json, created_at, updated_at, sizing_json FROM bots;
DROP TABLE bots;
ALTER TABLE bots_new RENAME TO bots;

CREATE TABLE bot_live_legs (
  bot_id       INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  leg          TEXT NOT NULL CHECK (leg IN ('leg_a','leg_b')),
  account_id   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
  venue_id     TEXT NOT NULL,
  tier         TEXT NOT NULL DEFAULT '',
  options_json TEXT NOT NULL DEFAULT '{}',
  PRIMARY KEY (bot_id, leg)
);
CREATE INDEX idx_bot_live_legs_account ON bot_live_legs(account_id);
INSERT OR IGNORE INTO bot_live_legs (bot_id, leg, account_id, venue_id, tier, options_json)
  SELECT l.bot_id, 'leg_a', l.hl_account_id, COALESCE((SELECT exchange FROM accounts WHERE id = l.hl_account_id), 'hyperliquid'), '',
         json_object('set_leverage', l.set_leverage, 'leverage', l.leverage)
    FROM bot_live l;
INSERT OR IGNORE INTO bot_live_legs (bot_id, leg, account_id, venue_id, tier, options_json)
  SELECT l.bot_id, 'leg_b', l.lt_account_id, COALESCE((SELECT exchange FROM accounts WHERE id = l.lt_account_id), 'lighter'), l.lt_tier,
         json_object('key_open', l.key_open, 'key_guard', l.key_guard, 'leverage', l.leverage)
    FROM bot_live l;

CREATE TABLE account_seq_new (
  account_id INTEGER PRIMARY KEY,
  hwm        INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
INSERT INTO account_seq_new SELECT lt_account_id, hwm, updated_at FROM account_seq;
DROP TABLE account_seq;
ALTER TABLE account_seq_new RENAME TO account_seq;
";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotLiveLegRow {
    pub bot_id: i64,
    pub leg: String,
    pub account_id: i64,
    pub venue_id: String,
    pub tier: String,
    pub options_json: String,
}

#[derive(Debug, Clone)]
pub struct BotLiveLegInput {
    pub leg: String,
    pub account_id: i64,
    pub venue_id: String,
    pub tier: String,
    pub options_json: String,
}

/// 每次实盘启动，意图序号在高水位之上再空出这么多（盖住“上次持久化之后、崩溃之前”发出去的序号）
pub const INTENT_STEP: u64 = 1_000_000;
/// Lighter 的 client_order_index 只给意图序号留了 32 位
const INTENT_LIMIT: u64 = 0xFFFF_FFFF - INTENT_STEP;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotLiveRow {
    pub bot_id: i64,
    pub hl_account_id: i64,
    pub lt_account_id: i64,
    /// `standard` / `premium`…（Lighter 费率档，影响成本模型）
    pub lt_tier: String,
    pub key_open: i64,
    pub key_guard: i64,
    pub leverage: i64,
    /// 启动时是否替 Hyperliquid 主 dex 设置逐仓杠杆；HIP-3 始终设置全仓。
    pub set_leverage: bool,
    /// 第一次实盘启动的时间
    pub live_since: Option<i64>,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct BotLiveInput {
    pub hl_account_id: i64,
    pub lt_account_id: i64,
    pub lt_tier: String,
    pub key_open: i64,
    pub key_guard: i64,
    pub leverage: i64,
    pub set_leverage: bool,
}

const LIVE_COLS: &str = "bot_id, hl_account_id, lt_account_id, lt_tier, key_open, key_guard, leverage, set_leverage, live_since, updated_at";

fn live_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<BotLiveRow> {
    Ok(BotLiveRow {
        bot_id: r.get(0)?,
        hl_account_id: r.get(1)?,
        lt_account_id: r.get(2)?,
        lt_tier: r.get(3)?,
        key_open: r.get(4)?,
        key_guard: r.get(5)?,
        leverage: r.get(6)?,
        set_leverage: r.get::<_, i64>(7)? != 0,
        live_since: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

impl Store {
    pub fn get_bot_live(&self, bot_id: i64) -> Result<Option<BotLiveRow>> {
        Ok(self.conn.query_row(&format!("SELECT {LIVE_COLS} FROM bot_live WHERE bot_id=?1"), params![bot_id], live_of).optional()?)
    }

    /// 写入（覆盖）一个 Bot 的实盘配置（同时同步到 `bot_live_legs`）。首次实盘时间保持不变。
    pub fn put_bot_live(&self, bot_id: i64, i: &BotLiveInput, now_ms: i64) -> Result<BotLiveRow> {
        let n = self.conn.execute(
            "INSERT INTO bot_live (bot_id, hl_account_id, lt_account_id, lt_tier, key_open, key_guard, leverage, set_leverage, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(bot_id) DO UPDATE SET hl_account_id=?2, lt_account_id=?3, lt_tier=?4, key_open=?5, key_guard=?6, leverage=?7, set_leverage=?8, updated_at=?9",
            params![bot_id, i.hl_account_id, i.lt_account_id, i.lt_tier, i.key_open, i.key_guard, i.leverage, i.set_leverage as i64, now_ms],
        );
        match n {
            Ok(_) => {}
            Err(e) if crate::catalog::is_fk(&e) => return Err(StoreError::Data("Bot 或账户不存在".into())),
            Err(e) => return Err(e.into()),
        }
        let ex_a: String = self.conn.query_row("SELECT exchange FROM accounts WHERE id=?1", params![i.hl_account_id], |r| r.get(0)).unwrap_or_else(|_| "hyperliquid".into());
        let ex_b: String = self.conn.query_row("SELECT exchange FROM accounts WHERE id=?1", params![i.lt_account_id], |r| r.get(0)).unwrap_or_else(|_| "lighter".into());
        let legs = [
            BotLiveLegInput {
                leg: "leg_a".into(),
                account_id: i.hl_account_id,
                venue_id: ex_a,
                tier: String::new(),
                options_json: serde_json::json!({ "set_leverage": i.set_leverage, "leverage": i.leverage }).to_string(),
            },
            BotLiveLegInput {
                leg: "leg_b".into(),
                account_id: i.lt_account_id,
                venue_id: ex_b,
                tier: i.lt_tier.clone(),
                options_json: serde_json::json!({ "key_open": i.key_open, "key_guard": i.key_guard, "leverage": i.leverage }).to_string(),
            },
        ];
        let _ = self.put_bot_live_legs(bot_id, &legs);
        self.get_bot_live(bot_id)?.ok_or(StoreError::NotFound)
    }

    pub fn put_bot_live_legs(&self, bot_id: i64, legs: &[BotLiveLegInput]) -> Result<()> {
        for l in legs {
            let r = self.conn.execute(
                "INSERT INTO bot_live_legs (bot_id, leg, account_id, venue_id, tier, options_json) VALUES (?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(bot_id, leg) DO UPDATE SET account_id=?3, venue_id=?4, tier=?5, options_json=?6",
                params![bot_id, l.leg, l.account_id, l.venue_id, l.tier, l.options_json],
            );
            if let Err(e) = r {
                if crate::catalog::is_fk(&e) {
                    return Err(StoreError::Data("Bot 或账户不存在".into()));
                }
                return Err(e.into());
            }
        }
        Ok(())
    }

    pub fn get_bot_live_legs(&self, bot_id: i64) -> Result<Vec<BotLiveLegRow>> {
        let mut st = self.conn.prepare("SELECT bot_id, leg, account_id, venue_id, tier, options_json FROM bot_live_legs WHERE bot_id=?1 ORDER BY leg")?;
        let rows = st
            .query_map(params![bot_id], |r| {
                Ok(BotLiveLegRow { bot_id: r.get(0)?, leg: r.get(1)?, account_id: r.get(2)?, venue_id: r.get(3)?, tier: r.get(4)?, options_json: r.get(5)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_bot_live_legs(&self) -> Result<Vec<BotLiveLegRow>> {
        let mut st = self.conn.prepare("SELECT bot_id, leg, account_id, venue_id, tier, options_json FROM bot_live_legs ORDER BY bot_id, leg")?;
        let rows = st
            .query_map([], |r| {
                Ok(BotLiveLegRow { bot_id: r.get(0)?, leg: r.get(1)?, account_id: r.get(2)?, venue_id: r.get(3)?, tier: r.get(4)?, options_json: r.get(5)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_bot_lives(&self) -> Result<Vec<BotLiveRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {LIVE_COLS} FROM bot_live ORDER BY bot_id"))?;
        let rows = st.query_map([], live_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete_bot_live(&self, bot_id: i64) -> Result<bool> {
        let a = self.conn.execute("DELETE FROM bot_live_legs WHERE bot_id=?1", params![bot_id])?;
        let b = self.conn.execute("DELETE FROM bot_live WHERE bot_id=?1", params![bot_id])?;
        Ok(a > 0 || b > 0)
    }

    /// 切换 Bot 的运行模式（`paper` / `live`）。调用方负责先确认 Bot 已停止。
    pub fn set_bot_mode(&self, bot_id: i64, mode: &str, now_ms: i64) -> Result<()> {
        if !matches!(mode, "paper" | "live") {
            return Err(StoreError::Data(format!("未知的运行模式：{mode}")));
        }
        if self.conn.execute("UPDATE bots SET mode=?2, updated_at=?3 WHERE id=?1", params![bot_id, mode, now_ms])? == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 配置了这个账户的实盘 Bot：`(bot id, 名称)`。删除账户前检查引用；运行时独占由 Runtime 判断。
    pub fn live_bots_of_account(&self, account_id: i64) -> Result<Vec<(i64, String)>> {
        let mut st = self.conn.prepare(
            "SELECT b.id, b.name FROM bot_live l JOIN bots b ON b.id = l.bot_id WHERE l.hl_account_id=?1 OR l.lt_account_id=?1 ORDER BY b.id",
        )?;
        let rows = st.query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 第一次实盘启动：记下时间（只记第一次）
    pub fn mark_live_since(&self, bot_id: i64, now_ms: i64) -> Result<()> {
        self.conn.execute("UPDATE bot_live SET live_since=?2 WHERE bot_id=?1 AND live_since IS NULL", params![bot_id, now_ms])?;
        Ok(())
    }

    // ------------------------------------------------------------ 实盘 lot（重启恢复）
    //
    // 实盘的 lot 对应交易所里真实的两腿持仓：进程重启后必须恢复，启动对账才能核对“交易所持仓 = lot 推算”。
    // 不恢复的话，任何带着未平 lot 的重启都会被当成“来历不明的持仓”而冻结。纸面不用这张表（模拟交易所重启是空仓）。

    pub fn put_bot_lots(&self, bot_id: i64, ts_ms: i64, json: &str) -> Result<()> {
        let n = self.conn.execute("INSERT INTO bot_lots (bot_id, ts, json) VALUES (?1,?2,?3) ON CONFLICT(bot_id) DO UPDATE SET ts=?2, json=?3", params![bot_id, ts_ms, json]);
        match n {
            Ok(_) => Ok(()),
            Err(e) if crate::catalog::is_fk(&e) => Err(StoreError::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    /// `(时间, lot JSON)`
    pub fn get_bot_lots(&self, bot_id: i64) -> Result<Option<(i64, String)>> {
        Ok(self.conn.query_row("SELECT ts, json FROM bot_lots WHERE bot_id=?1", params![bot_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }

    /// 每个 Bot 在库里还有几个未平的实盘 lot（只列 > 0 的）：`(bot id, 个数)`
    pub fn bot_lot_counts(&self) -> Result<Vec<(i64, usize)>> {
        let mut st = self.conn.prepare("SELECT bot_id, json_array_length(json) FROM bot_lots WHERE json_valid(json) AND json_array_length(json) > 0 ORDER BY bot_id")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as usize)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 忘掉库里保存的 lot（操作员确认交易所上的仓位已经手工处理掉了）。返回是否真的有东西被删。
    pub fn delete_bot_lots(&self, bot_id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM bot_lots WHERE bot_id=?1", params![bot_id])? > 0)
    }

    // ------------------------------------------------------------ 意图序号高水位

    /// 为一次实盘启动保留意图序号起点：`高水位 + INTENT_STEP`，并立刻把它写成新的高水位——
    /// 就算这次启动后马上崩溃，下一次也一定比它大。序号空间（32 位）用尽时返回错误，不回绕。
    pub fn reserve_intent_base(&self, account_id: i64, now_ms: i64) -> Result<u64> {
        let hwm: i64 = self.conn.query_row("SELECT hwm FROM account_seq WHERE account_id=?1", params![account_id], |r| r.get(0)).optional()?.unwrap_or(0);
        let base = (hwm.max(0) as u64) + INTENT_STEP;
        if base > INTENT_LIMIT {
            return Err(StoreError::Data("该账户的意图序号空间已用尽（32 位），不能再启动实盘；请联系开发者".into()));
        }
        self.conn.execute(
            "INSERT INTO account_seq (account_id, hwm, updated_at) VALUES (?1,?2,?3) ON CONFLICT(account_id) DO UPDATE SET hwm=?2, updated_at=?3",
            params![account_id, base as i64, now_ms],
        )?;
        Ok(base)
    }

    /// 记录运行中实际用到的最大意图序号（只升不降）
    pub fn note_intent_high_water(&self, account_id: i64, value: u64, now_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO account_seq (account_id, hwm, updated_at) VALUES (?1,?2,?3) ON CONFLICT(account_id) DO UPDATE SET hwm=MAX(hwm, ?2), updated_at=?3",
            params![account_id, value.min(i64::MAX as u64) as i64, now_ms],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewAccount, NewBot};

    fn account(s: &mut Store, exchange: &str, label: &str) -> i64 {
        s.create_account(None, &NewAccount { exchange: exchange.into(), label: label.into(), network: "mainnet".into(), rest_url: None, enabled: true, notes: String::new(), params_json: "{}".into() }, &[], 1).unwrap()
    }

    fn setup() -> (Store, i64, i64, i64) {
        let mut s = Store::open_memory().unwrap();
        let hl = account(&mut s, "hyperliquid", "hl-1");
        let lt = account(&mut s, "lighter", "lt-1");
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let bot = s.create_bot(&NewBot { name: "b".into(), note: String::new(), strategy_id: st.id, mode: "paper".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into() }, &[], 1).unwrap();
        (s, bot.id, hl, lt)
    }

    fn input(hl: i64, lt: i64) -> BotLiveInput {
        BotLiveInput { hl_account_id: hl, lt_account_id: lt, lt_tier: "standard".into(), key_open: 4, key_guard: 5, leverage: 3, set_leverage: false }
    }

    #[test]
    fn live_config_keeps_live_since_across_edits() {
        let (s, bot, hl, lt) = setup();
        assert!(s.get_bot_live(bot).unwrap().is_none());
        let row = s.put_bot_live(bot, &input(hl, lt), 10).unwrap();
        assert_eq!((row.key_open, row.key_guard, row.live_since), (4, 5, None));
        s.mark_live_since(bot, 20).unwrap();
        s.mark_live_since(bot, 99).unwrap(); // 只记第一次
        // 改配置（换 key）不能改首次实盘时间
        let mut i = input(hl, lt);
        i.key_open = 6;
        let row = s.put_bot_live(bot, &i, 30).unwrap();
        assert_eq!((row.key_open, row.live_since, row.updated_at), (6, Some(20), 30));
        assert!(matches!(s.put_bot_live(9999, &input(hl, lt), 1), Err(StoreError::Data(_))));
        assert!(matches!(s.put_bot_live(bot, &input(hl, 9999), 1), Err(StoreError::Data(_))));
    }

    #[test]
    fn accounts_used_by_live_bots_are_listed_and_cannot_be_deleted_from_under_them() {
        let (s, bot, hl, lt) = setup();
        s.put_bot_live(bot, &input(hl, lt), 1).unwrap();
        assert_eq!(s.live_bots_of_account(hl).unwrap(), vec![(bot, "b".to_string())]);
        assert_eq!(s.live_bots_of_account(lt).unwrap(), vec![(bot, "b".to_string())]);
        assert!(s.live_bots_of_account(9999).unwrap().is_empty());
        match s.delete_account(hl) {
            Err(StoreError::InUse(m)) => assert!(m.contains('b'), "{m}"),
            other => panic!("{other:?}"),
        }
        // 配置删掉后才能删账户；Bot 删了配置跟着删
        assert!(s.delete_bot_live(bot).unwrap());
        assert!(s.delete_account(hl).unwrap());
        s.put_bot_live(bot, &input(0, lt), 1).unwrap_err();
    }

    #[test]
    fn mode_switch_validates_and_intent_base_only_ever_grows() {
        let (s, bot, _hl, lt) = setup();
        s.set_bot_mode(bot, "live", 5).unwrap();
        assert_eq!(s.get_bot(bot).unwrap().unwrap().mode, "live");
        assert!(matches!(s.set_bot_mode(bot, "yolo", 5), Err(StoreError::Data(_))));
        assert!(matches!(s.set_bot_mode(9999, "paper", 5), Err(StoreError::NotFound)));

        // 第一次启动：从 0 + 步长开始；紧接着再启动（哪怕上一次什么都没发）也一定更大
        let b1 = s.reserve_intent_base(lt, 1).unwrap();
        let b2 = s.reserve_intent_base(lt, 2).unwrap();
        assert_eq!((b1, b2), (INTENT_STEP, 2 * INTENT_STEP));
        // 运行中实际用到了更大的序号：记下，下次启动在它之上
        s.note_intent_high_water(lt, 2 * INTENT_STEP + 777, 3).unwrap();
        s.note_intent_high_water(lt, 5, 4).unwrap(); // 只升不降
        assert_eq!(s.reserve_intent_base(lt, 5).unwrap(), 3 * INTENT_STEP + 777);
        // 账户之间互不影响
        assert_eq!(s.reserve_intent_base(lt + 100, 5).unwrap(), INTENT_STEP);
        // 实盘 lot 的存取（覆盖写）；Bot 删除时跟着删
        assert!(s.get_bot_lots(bot).unwrap().is_none());
        s.put_bot_lots(bot, 1, "[1]").unwrap();
        s.put_bot_lots(bot, 2, "[1,2]").unwrap();
        assert_eq!(s.get_bot_lots(bot).unwrap(), Some((2, "[1,2]".to_string())));
        assert!(matches!(s.put_bot_lots(9999, 1, "[]"), Err(StoreError::NotFound)));
        // 未平 lot 的个数（空数组和损坏的 JSON 不算）
        assert_eq!(s.bot_lot_counts().unwrap(), vec![(bot, 2)]);
        s.put_bot_lots(bot, 3, "[]").unwrap();
        assert!(s.bot_lot_counts().unwrap().is_empty());
        s.put_bot_lots(bot, 4, "not json").unwrap();
        assert!(s.bot_lot_counts().unwrap().is_empty());
        s.put_bot_lots(bot, 5, "[1]").unwrap();
        assert!(s.delete_bot_lots(bot).unwrap() && !s.delete_bot_lots(bot).unwrap());
        s.put_bot_lots(bot, 2, "[1,2]").unwrap();
        s.put_bot_lots(bot, 2, "[1,2]").unwrap();
        // 32 位用尽：报错，不回绕
        s.note_intent_high_water(lt, INTENT_LIMIT, 6).unwrap();
        assert!(matches!(s.reserve_intent_base(lt, 7), Err(StoreError::Data(m)) if m.contains("用尽")));
    }
}
