//! 回测作业与运行时设置的持久化（迁移 v5）。
//!
//! 约定：
//! - 作业行存**复现所需的一切**：当时的完整参数快照（`params_json`）、匹配对 / 时间范围 / 纸面参数 / 录制目录（`config_json`）。
//!   模板之后怎么改都不影响这一次回测的可复现性；模板被删了作业照样保留（`strategy_id` 置空，名称和版本留在行里）；
//! - 报告是一大坨 JSON，列表只返回摘要（不带 `report_json`），点开单个作业才读；
//! - 进程重启时还在 `queued` / `running` 的作业不会再继续跑：启动时统一标成 `failed`（“进程重启中断”）。

use crate::{Result, Store, StoreError};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;

pub(crate) const SCHEMA_V5: &str = "
CREATE TABLE runtime_settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE backtest_jobs (
  id               INTEGER PRIMARY KEY AUTOINCREMENT,
  strategy_id      INTEGER REFERENCES strategies(id) ON DELETE SET NULL,
  strategy_name    TEXT NOT NULL,
  strategy_version INTEGER NOT NULL,
  params_json      TEXT NOT NULL,
  config_json      TEXT NOT NULL,
  status           TEXT NOT NULL CHECK (status IN ('queued','running','done','failed','cancelled')),
  progress         REAL NOT NULL DEFAULT 0,
  error            TEXT,
  report_json      TEXT,
  created_at       INTEGER NOT NULL,
  started_at       INTEGER,
  finished_at      INTEGER
);
CREATE INDEX idx_backtest_strategy ON backtest_jobs(strategy_id, id);
";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BacktestJob {
    pub id: i64,
    pub strategy_id: Option<i64>,
    pub strategy_name: String,
    pub strategy_version: i64,
    /// 当时的完整参数快照；接口层按需输出
    #[serde(skip_serializing)]
    pub params_json: String,
    /// 匹配对 / 时间范围 / 纸面参数 / 录制目录；接口层解析后输出
    #[serde(skip_serializing)]
    pub config_json: String,
    /// `queued` / `running` / `done` / `failed` / `cancelled`
    pub status: String,
    /// 0..1
    pub progress: f64,
    pub error: Option<String>,
    /// 报告 JSON（只有 `get_backtest_job` 才会带上，列表里是 `None`）
    #[serde(skip_serializing)]
    pub report_json: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// 完成的作业的几个汇总数（直接从报告 JSON 里取，列表不用把整份报告读出来）
    pub summary: Option<JobSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobSummary {
    pub frames: i64,
    pub trades: i64,
    pub net_usd: f64,
}

const COLS: &str = "id, strategy_id, strategy_name, strategy_version, params_json, config_json, status, progress, error, created_at, started_at, finished_at, \
json_extract(report_json,'$.frames'), json_extract(report_json,'$.trades'), json_extract(report_json,'$.net_usd')";

fn job_of(r: &Row<'_>) -> rusqlite::Result<BacktestJob> {
    Ok(BacktestJob {
        id: r.get(0)?,
        strategy_id: r.get(1)?,
        strategy_name: r.get(2)?,
        strategy_version: r.get(3)?,
        params_json: r.get(4)?,
        config_json: r.get(5)?,
        status: r.get(6)?,
        progress: r.get(7)?,
        error: r.get(8)?,
        report_json: None,
        created_at: r.get(9)?,
        started_at: r.get(10)?,
        finished_at: r.get(11)?,
        summary: match (r.get::<_, Option<i64>>(12)?, r.get::<_, Option<i64>>(13)?, r.get::<_, Option<f64>>(14)?) {
            (Some(frames), Some(trades), Some(net_usd)) => Some(JobSummary { frames, trades, net_usd }),
            _ => None,
        },
    })
}

impl Store {
    pub fn create_backtest_job(&self, strategy_id: i64, strategy_name: &str, strategy_version: i64, params_json: &str, config_json: &str, now_ms: i64) -> Result<BacktestJob> {
        match self.conn.execute(
            "INSERT INTO backtest_jobs (strategy_id, strategy_name, strategy_version, params_json, config_json, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6)",
            params![strategy_id, strategy_name, strategy_version, params_json, config_json, now_ms],
        ) {
            Ok(_) => {}
            Err(e) if crate::catalog::is_fk(&e) => return Err(StoreError::Data("策略模板不存在".into())),
            Err(e) => return Err(e.into()),
        }
        let id = self.conn.last_insert_rowid();
        self.get_backtest_job(id)?.ok_or(StoreError::NotFound)
    }

    /// 列表（不带报告）。`strategy_id` 为空 = 全部。新的在前。
    pub fn list_backtest_jobs(&self, strategy_id: Option<i64>, limit: usize) -> Result<Vec<BacktestJob>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLS} FROM backtest_jobs WHERE (?1 IS NULL OR strategy_id = ?1) \
             AND CASE WHEN json_valid(config_json) THEN COALESCE(json_extract(config_json, '$.algo'), 'e1') = 'e1' ELSE 1 END \
             ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![strategy_id, limit as i64], job_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 单个作业，**带报告**
    pub fn get_backtest_job(&self, id: i64) -> Result<Option<BacktestJob>> {
        let row = self
            .conn
            .query_row(&format!("SELECT {COLS}, report_json FROM backtest_jobs WHERE id=?1"), params![id], |r| {
                let mut j = job_of(r)?;
                j.report_json = r.get(15)?;
                Ok(j)
            })
            .optional()?;
        Ok(row)
    }

    pub fn mark_backtest_running(&self, id: i64, now_ms: i64) -> Result<()> {
        self.conn.execute("UPDATE backtest_jobs SET status='running', started_at=?2 WHERE id=?1 AND status='queued'", params![id, now_ms])?;
        Ok(())
    }

    pub fn set_backtest_progress(&self, id: i64, progress: f64) -> Result<()> {
        self.conn.execute("UPDATE backtest_jobs SET progress=?2 WHERE id=?1 AND status='running'", params![id, progress.clamp(0.0, 1.0)])?;
        Ok(())
    }

    /// 结束一个作业：`done`（带报告）/ `failed`（带原因）/ `cancelled`。已经结束的作业不会被覆盖。
    pub fn finish_backtest_job(&self, id: i64, status: &str, error: Option<&str>, report_json: Option<&str>, now_ms: i64) -> Result<()> {
        if !matches!(status, "done" | "failed" | "cancelled") {
            return Err(StoreError::Data(format!("不是结束状态：{status}")));
        }
        let progress = if status == "done" { 1.0 } else { -1.0 };
        self.conn.execute(
            "UPDATE backtest_jobs SET status=?2, error=?3, report_json=?4, finished_at=?5, progress = CASE WHEN ?6 >= 0 THEN ?6 ELSE progress END WHERE id=?1 AND status IN ('queued','running')",
            params![id, status, error, report_json, now_ms, progress],
        )?;
        Ok(())
    }

    pub fn delete_backtest_job(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM backtest_jobs WHERE id=?1", params![id])? > 0)
    }

    /// 只保留最新的 `keep` 个**已结束**的作业（报告可能有一两兆，不清理的话库会无限长大）。排队 / 运行中的不动。返回删掉的条数。
    pub fn prune_backtest_jobs(&self, keep: usize) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM backtest_jobs WHERE status IN ('done','failed','cancelled') AND id NOT IN (SELECT id FROM backtest_jobs WHERE status IN ('done','failed','cancelled') ORDER BY id DESC LIMIT ?1)",
            params![keep as i64],
        )?)
    }

    /// 启动时调用：上一次运行留下的 queued / running 作业不会再继续，标成 failed。返回条数。
    pub fn fail_interrupted_backtests(&self, now_ms: i64) -> Result<usize> {
        Ok(self.conn.execute("UPDATE backtest_jobs SET status='failed', error='进程重启，作业被中断', finished_at=?1 WHERE status IN ('queued','running')", params![now_ms])?)
    }

    // ------------------------------------------------------------ 运行时设置（键值）

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM runtime_settings WHERE key=?1", params![key], |r| r.get(0)).optional()?)
    }

    /// 键以 `prefix` 开头的所有设置：`(键, 值)`
    pub fn settings_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let like = format!("{}%", prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let mut st = self.conn.prepare("SELECT key, value FROM runtime_settings WHERE key LIKE ?1 ESCAPE '\\' ORDER BY key")?;
        let rows = st.query_map(params![like], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute("INSERT INTO runtime_settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=?2", params![key, value])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_keep_their_snapshot_survive_template_deletion_and_never_regress() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let j = s.create_backtest_job(st.id, "t", 2, r#"{"p":1}"#, r#"{"from":1}"#, 100).unwrap();
        assert_eq!((j.status.as_str(), j.progress, j.strategy_version), ("queued", 0.0, 2));
        assert!(matches!(s.create_backtest_job(9999, "x", 1, "{}", "{}", 1), Err(StoreError::Data(_))));
        // 进度只在 running 时更新；排队中的更新被忽略
        s.set_backtest_progress(j.id, 0.5).unwrap();
        assert_eq!(s.get_backtest_job(j.id).unwrap().unwrap().progress, 0.0);
        s.mark_backtest_running(j.id, 110).unwrap();
        s.set_backtest_progress(j.id, 0.4).unwrap();
        s.set_backtest_progress(j.id, 7.0).unwrap(); // 夹在 0..1
        let r = s.get_backtest_job(j.id).unwrap().unwrap();
        assert_eq!((r.status.as_str(), r.progress, r.started_at), ("running", 1.0, Some(110)));
        // 列表不带报告；单个才带
        s.finish_backtest_job(j.id, "done", None, Some(r#"{"frames":10,"trades":3,"net_usd":1.5}"#), 200).unwrap();
        let listed = &s.list_backtest_jobs(None, 10).unwrap()[0];
        assert!(listed.report_json.is_none());
        // 列表不读整份报告，但能看到汇总
        assert_eq!(listed.summary, Some(JobSummary { frames: 10, trades: 3, net_usd: 1.5 }));
        let done = s.get_backtest_job(j.id).unwrap().unwrap();
        assert_eq!((done.status.as_str(), done.progress, done.report_json.as_deref(), done.finished_at), ("done", 1.0, Some(r#"{"frames":10,"trades":3,"net_usd":1.5}"#), Some(200)));
        // 已经结束的作业不会被后来的“取消 / 失败”覆盖
        s.finish_backtest_job(j.id, "cancelled", None, None, 300).unwrap();
        assert_eq!(s.get_backtest_job(j.id).unwrap().unwrap().status, "done");
        assert!(s.finish_backtest_job(j.id, "running", None, None, 1).is_err());
        // 模板删了，作业还在，只是不再关联模板；名称和版本留在行里
        s.delete_strategy(st.id).unwrap();
        let kept = s.get_backtest_job(j.id).unwrap().unwrap();
        assert_eq!((kept.strategy_id, kept.strategy_name.as_str(), kept.params_json.as_str()), (None, "t", r#"{"p":1}"#));
        // 按模板过滤
        let st2 = s.create_strategy("t2", "", "{}", "o", "", 1).unwrap();
        s.create_backtest_job(st2.id, "t2", 1, "{}", "{}", 400).unwrap();
        assert_eq!(s.list_backtest_jobs(Some(st2.id), 10).unwrap().len(), 1);
        assert_eq!(s.list_backtest_jobs(None, 10).unwrap().len(), 2);
        // 重启：排队 / 运行中的统一失败；已经结束的不动
        assert_eq!(s.fail_interrupted_backtests(500).unwrap(), 1);
        let f = s.list_backtest_jobs(Some(st2.id), 10).unwrap();
        assert_eq!((f[0].status.as_str(), f[0].error.as_deref()), ("failed", Some("进程重启，作业被中断")));
        assert!(s.delete_backtest_job(j.id).unwrap() && !s.delete_backtest_job(j.id).unwrap());
    }

    #[test]
    fn pruning_keeps_the_newest_finished_jobs_and_never_touches_active_ones() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        let mut ids = Vec::new();
        for i in 0..6 {
            let j = s.create_backtest_job(st.id, "t", 1, "{}", "{}", i).unwrap();
            // 0,1,2 done；3 failed；4 cancelled；5 保持 queued
            match i {
                0..=2 => s.finish_backtest_job(j.id, "done", None, Some("{}"), 10).unwrap(),
                3 => s.finish_backtest_job(j.id, "failed", Some("x"), None, 10).unwrap(),
                4 => s.finish_backtest_job(j.id, "cancelled", None, None, 10).unwrap(),
                _ => {}
            }
            ids.push(j.id);
        }
        // 已结束的有 5 个（id 1–5 中的前五个）：只留最新 2 个（failed 的 #4 和 cancelled 的 #5），其余 3 个删掉
        assert_eq!(s.prune_backtest_jobs(2).unwrap(), 3);
        let left: Vec<i64> = s.list_backtest_jobs(None, 10).unwrap().iter().map(|j| j.id).collect();
        assert_eq!(left, vec![ids[5], ids[4], ids[3]], "排队中的 #6 不动，最新的两个已结束作业保留");
        assert_eq!(s.prune_backtest_jobs(2).unwrap(), 0, "幂等");
        assert_eq!(s.prune_backtest_jobs(0).unwrap(), 2, "keep = 0 也不会碰排队 / 运行中的");
        assert_eq!(s.list_backtest_jobs(None, 10).unwrap().len(), 1);
    }

    #[test]
    fn settings_are_a_tiny_key_value_store() {
        let s = Store::open_memory().unwrap();
        assert_eq!(s.get_setting("record_enabled").unwrap(), None);
        s.set_setting("record_enabled", "1").unwrap();
        assert_eq!(s.get_setting("record_enabled").unwrap().as_deref(), Some("1"));
        s.set_setting("record_enabled", "0").unwrap();
        assert_eq!(s.get_setting("record_enabled").unwrap().as_deref(), Some("0"));
        s.set_setting("paper_first_start:1", "100").unwrap();
        s.set_setting("paper_first_start:22", "200").unwrap();
        s.set_setting("paperXfirst_start:3", "300").unwrap(); // `_` 不是通配符
        assert_eq!(s.settings_with_prefix("paper_first_start:").unwrap(), vec![("paper_first_start:1".to_string(), "100".to_string()), ("paper_first_start:22".to_string(), "200".to_string())]);
    }
}
