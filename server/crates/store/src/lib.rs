//! moi-store：SQLite 持久化——交易所账户、加密后的密钥、保险库头部、审计日志。
//!
//! - 单连接（WAL、外键开启、`busy_timeout`），由上层放进 `Mutex` 并在 `spawn_blocking` 里调用。
//! - 表结构随 `PRAGMA user_version` 迁移。
//! - 私钥只以密文进库（见 `moi_accounts::vault`），密文的 AAD 绑定账户 id 与槽位；
//!   `hint` 只是给人看的脱敏提示，不能还原密钥。

use moi_accounts::vault::{secret_aad, MasterKey, Sealed, VaultError, VaultHeader};
mod agent;
mod backtests;
mod bots;
mod catalog;
mod live;
mod strategy;
mod users;
pub use agent::*;
pub use backtests::*;
pub use bots::*;
pub use catalog::*;
pub use live::*;
pub use strategy::*;
pub use users::*;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::path::Path;
use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("名称「{0}」已被占用")]
    LabelTaken(String),
    #[error("账户不存在")]
    NotFound,
    #[error("密钥库已经初始化")]
    VaultExists,
    /// 被别的数据引用，不能删除
    #[error("{0}")]
    InUse(String),
    #[error("这一对已经匹配过了")]
    PairExists,
    /// 乐观并发：调用方基于的版本已经过期。`current` 是数据库里现在的版本
    #[error("版本已变化：当前是 v{current}，请刷新后重试")]
    VersionConflict { current: i64 },
    #[error("{0}")]
    Vault(#[from] VaultError),
    #[error("数据库错误: {0}")]
    Sql(rusqlite::Error),
    #[error("数据格式错误: {0}")]
    Data(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sql(e)
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

const SCHEMA_V1: &str = "
CREATE TABLE vault_meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE accounts (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  exchange        TEXT NOT NULL CHECK (exchange IN ('hyperliquid','lighter')),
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
CREATE TABLE account_keys (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  slot       TEXT NOT NULL,
  hint       TEXT NOT NULL,
  nonce      BLOB NOT NULL,
  ct         BLOB NOT NULL,
  created_at INTEGER NOT NULL,
  UNIQUE (account_id, slot)
);
CREATE TABLE audit_log (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  ts          INTEGER NOT NULL,
  action      TEXT NOT NULL,
  target      TEXT NOT NULL DEFAULT '',
  detail      TEXT NOT NULL DEFAULT '',
  remote_addr TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_audit_ts ON audit_log(ts DESC);
";

/// 按 `user_version` 逐版迁移；以后加表/加列就在这里追加一项。
/// v8 曾用于跨所对冲策略，现已移除（保留空槽位兼容历史库版本，v10 清理旧表）；v11 解除双所硬编码约束；v12 泛化 bots/bot_live_legs/account_seq；v13 增加分层 kill。
const MIGRATIONS: &[&str] = &[
    SCHEMA_V1,
    catalog::SCHEMA_V2,
    strategy::SCHEMA_V3,
    bots::SCHEMA_V4,
    backtests::SCHEMA_V5,
    live::SCHEMA_V6,
    users::SCHEMA_V7,
    "",
    bots::SCHEMA_V9,
    "DROP TABLE IF EXISTS hedge_rounds;",
    catalog::SCHEMA_V11,
    live::SCHEMA_V12,
    bots::SCHEMA_V13,
    bots::SCHEMA_V14,
    bots::SCHEMA_V15,
    bots::SCHEMA_V16,
    agent::SCHEMA_V17,
];

pub struct Store {
    conn: Connection,
}

/// 一把密钥的元信息（不含密文）
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeyMeta {
    pub slot: String,
    pub hint: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LastCheck {
    pub at: i64,
    pub ok: bool,
    /// 校验结果清单（JSON 文本，由 API 层生成）
    pub json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountRow {
    pub id: i64,
    pub exchange: String,
    pub label: String,
    pub network: String,
    pub rest_url: Option<String>,
    pub enabled: bool,
    pub notes: String,
    /// 交易所专属的非机密字段（JSON 文本）
    pub params_json: String,
    pub keys: Vec<KeyMeta>,
    pub last_check: Option<LastCheck>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewAccount {
    pub exchange: String,
    pub label: String,
    pub network: String,
    pub rest_url: Option<String>,
    pub enabled: bool,
    pub notes: String,
    pub params_json: String,
}

/// 局部更新：`None` 表示不改
#[derive(Debug, Clone, Default)]
pub struct AccountPatch {
    pub label: Option<String>,
    pub network: Option<String>,
    /// `Some(None)` 清空覆盖地址
    pub rest_url: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub notes: Option<String>,
    pub params_json: Option<String>,
}

/// 要写入的一把密钥（明文只在这一刻存在，调用方负责传入后清零）
pub struct SecretInput<'a> {
    pub slot: &'a str,
    pub hint: &'a str,
    pub plaintext: &'a str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditRow {
    pub id: i64,
    pub ts: i64,
    pub action: String,
    pub target: String,
    pub detail: String,
    pub remote_addr: String,
}

const ACCOUNT_COLS: &str = "id, exchange, label, network, rest_url, enabled, notes, params_json, last_check_at, last_check_ok, last_check_json, created_at, updated_at";

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let data_err = |what: &str, e: std::io::Error| StoreError::Data(format!("{what}: {e}"));
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            // 只有目录是我们新建的才收紧权限；用户指定的已有目录（比如 `.`）不动
            let created = !dir.exists();
            std::fs::create_dir_all(dir).map_err(|e| data_err("创建数据目录失败", e))?;
            #[cfg(unix)]
            if created {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| data_err("设置数据目录权限失败", e))?;
            }
            let _ = created;
        }
        // 数据库里是加密后的密钥：文件只给所有者读写。先建好空文件再交给 SQLite，WAL / SHM 文件会继承这个权限
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            if !path.exists() {
                std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(|e| data_err("创建数据库文件失败", e))?;
            } else {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| data_err("设置数据库文件权限失败", e))?;
            }
            // 旧版本留下的 WAL / SHM 文件也一并收紧
            for ext in ["-wal", "-shm"] {
                let side = std::path::PathBuf::from(format!("{}{ext}", path.display()));
                if side.exists() {
                    let _ = std::fs::set_permissions(&side, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        Self::init(Connection::open(path)?, true)
    }

    pub fn open_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, false)
    }

    fn init(conn: Connection, file: bool) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        if file {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        let mut s = Self { conn };
        s.migrate()?;
        Ok(s)
    }

    fn migrate(&mut self) -> Result<()> {
        let cur: usize = self.conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? as usize;
        if cur > MIGRATIONS.len() {
            return Err(StoreError::Data(format!("数据库版本 {cur} 比程序支持的 {} 新", MIGRATIONS.len())));
        }
        if cur == MIGRATIONS.len() {
            return Ok(());
        }
        // SQLite 重建表（去除 CHECK / 重命名列）时需先在事务外关闭外键，迁移完再重新打开并做一致性检查
        self.conn.pragma_update(None, "foreign_keys", "OFF")?;
        let res = (|| -> Result<()> {
            for (i, sql) in MIGRATIONS.iter().enumerate().skip(cur) {
                let tx = self.conn.transaction()?;
                // 迁移 v16（下标 15）：历史 v8 曾给 strategies 加过 kind 列，线上库可能已存在；缺列时再补列
                if i == 15 {
                    let has_kind: bool = {
                        let mut st = tx.prepare("PRAGMA table_info(strategies)")?;
                        let cols = st.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
                        cols.iter().any(|c| c == "kind")
                    };
                    if !has_kind {
                        tx.execute_batch("ALTER TABLE strategies ADD COLUMN kind TEXT NOT NULL DEFAULT 'spread_arb';")?;
                    }
                }
                tx.execute_batch(sql)?;
                tx.pragma_update(None, "user_version", (i + 1) as i64)?;
                tx.commit()?;
            }
            Ok(())
        })();
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        res?;
        let fk_err: Option<String> = self.conn.query_row("PRAGMA foreign_key_check", [], |r| r.get::<_, String>(0)).optional()?;
        if let Some(table) = fk_err {
            return Err(StoreError::Data(format!("数据库迁移后外键校验失败：{table}")));
        }
        Ok(())
    }

    // ------------------------------------------------------------ 保险库头部

    pub fn vault_header(&self) -> Result<Option<VaultHeader>> {
        let raw: Option<String> = self.conn.query_row("SELECT value FROM vault_meta WHERE key='header'", [], |r| r.get(0)).optional()?;
        raw.map(|s| VaultHeader::from_json(&s).map_err(StoreError::from)).transpose()
    }

    /// 只允许写一次；已有头部时返回 `VaultExists`（不会覆盖，避免误操作把已有密文变成废数据）
    pub fn init_vault(&self, header: &VaultHeader) -> Result<()> {
        let n = self.conn.execute("INSERT OR IGNORE INTO vault_meta(key, value) VALUES('header', ?1)", params![header.to_json()])?;
        if n == 0 {
            return Err(StoreError::VaultExists);
        }
        Ok(())
    }

    // ------------------------------------------------------------ 账户

    fn read_account(&self, r: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRow> {
        let id: i64 = r.get(0)?;
        let last_at: Option<i64> = r.get(8)?;
        let last_ok: Option<i64> = r.get(9)?;
        let last_json: Option<String> = r.get(10)?;
        let keys = self.keys_of(id)?;
        Ok(AccountRow {
            id,
            exchange: r.get(1)?,
            label: r.get(2)?,
            network: r.get(3)?,
            rest_url: r.get(4)?,
            enabled: r.get::<_, i64>(5)? != 0,
            notes: r.get(6)?,
            params_json: r.get(7)?,
            keys,
            last_check: match (last_at, last_ok, last_json) {
                (Some(at), Some(ok), Some(json)) => Some(LastCheck { at, ok: ok != 0, json }),
                _ => None,
            },
            created_at: r.get(11)?,
            updated_at: r.get(12)?,
        })
    }

    fn keys_of(&self, account_id: i64) -> rusqlite::Result<Vec<KeyMeta>> {
        let mut st = self.conn.prepare_cached("SELECT slot, hint, created_at FROM account_keys WHERE account_id=?1 ORDER BY slot")?;
        let rows = st.query_map(params![account_id], |r| Ok(KeyMeta { slot: r.get(0)?, hint: r.get(1)?, created_at: r.get(2)? }))?;
        rows.collect()
    }

    pub fn list_accounts(&self) -> Result<Vec<AccountRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {ACCOUNT_COLS} FROM accounts ORDER BY id"))?;
        let rows = st.query_map([], |r| self.read_account(r))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_account(&self, id: i64) -> Result<Option<AccountRow>> {
        Ok(self.conn.query_row(&format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id=?1"), params![id], |r| self.read_account(r)).optional()?)
    }

    /// 新建账户并加密写入其密钥——同一个事务：要么全部成功，要么什么都不留下。
    pub fn create_account(&mut self, key: Option<&MasterKey>, a: &NewAccount, secrets: &[SecretInput<'_>], now_ms: i64) -> Result<i64> {
        if !secrets.is_empty() && key.is_none() {
            return Err(StoreError::Data("写入密钥需要先解锁".into()));
        }
        let tx = self.conn.transaction()?;
        let ins = tx.execute(
            "INSERT INTO accounts(exchange, label, network, rest_url, enabled, notes, params_json, created_at, updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8)",
            params![a.exchange, a.label, a.network, a.rest_url, a.enabled as i64, a.notes, a.params_json, now_ms],
        );
        if let Err(e) = ins {
            return Err(map_unique(e, &a.label));
        }
        let id = tx.last_insert_rowid();
        if let Some(key) = key {
            for s in secrets {
                put_secret(&tx, key, id, s, now_ms)?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    /// 局部更新元数据，并按需新增/替换/删除密钥。`key` 仅在 `secrets` 非空时需要。
    pub fn update_account(
        &mut self,
        id: i64,
        patch: &AccountPatch,
        key: Option<&MasterKey>,
        secrets: &[SecretInput<'_>],
        remove_slots: &[String],
        now_ms: i64,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let exists: bool = tx.query_row("SELECT 1 FROM accounts WHERE id=?1", params![id], |_| Ok(true)).optional()?.unwrap_or(false);
        if !exists {
            return Err(StoreError::NotFound);
        }
        let mut sets: Vec<&str> = Vec::new();
        let mut vals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        macro_rules! set {
            ($col:literal, $v:expr) => {{
                sets.push(concat!($col, "=?"));
                vals.push(Box::new($v));
            }};
        }
        if let Some(v) = &patch.label {
            set!("label", v.clone());
        }
        if let Some(v) = &patch.network {
            set!("network", v.clone());
        }
        if let Some(v) = &patch.rest_url {
            set!("rest_url", v.clone());
        }
        if let Some(v) = patch.enabled {
            set!("enabled", v as i64);
        }
        if let Some(v) = &patch.notes {
            set!("notes", v.clone());
        }
        if let Some(v) = &patch.params_json {
            set!("params_json", v.clone());
        }
        set!("updated_at", now_ms);
        let sql = format!("UPDATE accounts SET {} WHERE id=?", sets.join(", "));
        vals.push(Box::new(id));
        let label = patch.label.clone().unwrap_or_default();
        if let Err(e) = tx.execute(&sql, rusqlite::params_from_iter(vals.iter().map(|b| b.as_ref()))) {
            return Err(map_unique(e, &label));
        }
        if !secrets.is_empty() {
            let key = key.ok_or_else(|| StoreError::Data("写入密钥需要先解锁".into()))?;
            for s in secrets {
                put_secret(&tx, key, id, s, now_ms)?;
            }
        }
        for slot in remove_slots {
            tx.execute("DELETE FROM account_keys WHERE account_id=?1 AND slot=?2", params![id, slot])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_account(&self, id: i64) -> Result<bool> {
        // 被实盘配置用着：说清楚是哪些 Bot，而不是甩一句“外键约束失败”
        let users = self.live_bots_of_account(id)?;
        if !users.is_empty() {
            let names = users.iter().map(|(_, n)| format!("「{n}」")).collect::<Vec<_>>().join("、");
            return Err(StoreError::InUse(format!("这个账户正被 Bot {names} 的实盘配置使用，先去 Bot 管理里解除")));
        }
        Ok(self.conn.execute("DELETE FROM accounts WHERE id=?1", params![id])? > 0)
    }

    pub fn set_last_check(&self, id: i64, at_ms: i64, ok: bool, json: &str) -> Result<()> {
        let n = self.conn.execute("UPDATE accounts SET last_check_at=?2, last_check_ok=?3, last_check_json=?4 WHERE id=?1", params![id, at_ms, ok as i64, json])?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    // ------------------------------------------------------------ 密钥

    /// 解密一个账户的全部密钥：`(slot, 明文)`。明文用 `Zeroizing` 包着，用完即清零。
    pub fn load_secrets(&self, key: &MasterKey, account_id: i64) -> Result<Vec<(String, Zeroizing<String>)>> {
        let mut st = self.conn.prepare_cached("SELECT slot, nonce, ct FROM account_keys WHERE account_id=?1 ORDER BY slot")?;
        let rows = st.query_map(params![account_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, Vec<u8>>(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (slot, nonce, ct) = row?;
            let nonce: [u8; 24] = nonce.try_into().map_err(|_| StoreError::Data("密文随机数长度错误".into()))?;
            let plain = key.open_string(&secret_aad(account_id, &slot), &Sealed { nonce, ct })?;
            out.push((slot, plain));
        }
        Ok(out)
    }

    // ------------------------------------------------------------ 审计

    pub fn insert_audit(&self, ts_ms: i64, action: &str, target: &str, detail: &str, remote_addr: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO audit_log(ts, action, target, detail, remote_addr) VALUES(?1,?2,?3,?4,?5)",
            params![ts_ms, action, target, detail, remote_addr],
        )?;
        Ok(())
    }

    pub fn list_audit(&self, limit: usize) -> Result<Vec<AuditRow>> {
        let mut st = self.conn.prepare_cached("SELECT id, ts, action, target, detail, remote_addr FROM audit_log ORDER BY id DESC LIMIT ?1")?;
        let rows = st.query_map(params![limit.min(500) as i64], |r| {
            Ok(AuditRow { id: r.get(0)?, ts: r.get(1)?, action: r.get(2)?, target: r.get(3)?, detail: r.get(4)?, remote_addr: r.get(5)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn put_secret(tx: &rusqlite::Transaction<'_>, key: &MasterKey, account_id: i64, s: &SecretInput<'_>, now_ms: i64) -> Result<()> {
    let sealed = key.seal(&secret_aad(account_id, s.slot), s.plaintext.as_bytes())?;
    tx.execute(
        "INSERT INTO account_keys(account_id, slot, hint, nonce, ct, created_at) VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(account_id, slot) DO UPDATE SET hint=excluded.hint, nonce=excluded.nonce, ct=excluded.ct, created_at=excluded.created_at",
        params![account_id, s.slot, s.hint, sealed.nonce.to_vec(), sealed.ct, now_ms],
    )?;
    Ok(())
}

fn map_unique(e: rusqlite::Error, label: &str) -> StoreError {
    if let rusqlite::Error::SqliteFailure(f, Some(msg)) = &e {
        if f.code == rusqlite::ErrorCode::ConstraintViolation && msg.contains("accounts.label") {
            return StoreError::LabelTaken(label.to_string());
        }
    }
    StoreError::Sql(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_accounts::vault::KdfParams;

    const FAST: KdfParams = KdfParams { m_kib: 64, t: 1, p: 1 };
    const PASS: &str = "a very long passphrase";
    const SECRET: &str = "0xdeadbeefcafebabe0123456789abcdef0123456789abcdef0123456789abcdef";

    fn new_account(label: &str) -> NewAccount {
        NewAccount {
            exchange: "hyperliquid".into(),
            label: label.into(),
            network: "mainnet".into(),
            rest_url: None,
            enabled: true,
            notes: String::new(),
            params_json: r#"{"address":"0xabc"}"#.into(),
        }
    }

    fn setup() -> (Store, MasterKey) {
        let store = Store::open_memory().unwrap();
        let (h, key) = VaultHeader::create_with(PASS, FAST).unwrap();
        store.init_vault(&h).unwrap();
        (store, key)
    }

    #[test]
    fn vault_header_is_written_once_and_unlocks() {
        let (store, _) = setup();
        let h = store.vault_header().unwrap().unwrap();
        assert!(h.unlock(PASS).is_ok());
        let (h2, _) = VaultHeader::create_with(PASS, FAST).unwrap();
        assert!(matches!(store.init_vault(&h2), Err(StoreError::VaultExists)));
        assert_eq!(store.vault_header().unwrap().unwrap(), h, "已有头部不能被覆盖");
    }

    #[test]
    fn create_load_update_delete_with_secrets() {
        let (mut store, key) = setup();
        let id = store.create_account(Some(&key), &new_account("main"), &[SecretInput { slot: "agent", hint: "…cdef", plaintext: SECRET }], 1000).unwrap();
        let row = store.get_account(id).unwrap().unwrap();
        assert_eq!((row.label.as_str(), row.enabled, row.created_at), ("main", true, 1000));
        assert_eq!(row.keys, vec![KeyMeta { slot: "agent".into(), hint: "…cdef".into(), created_at: 1000 }]);
        let secrets = store.load_secrets(&key, id).unwrap();
        assert_eq!(secrets.len(), 1);
        assert_eq!((secrets[0].0.as_str(), secrets[0].1.as_str()), ("agent", SECRET));

        // 只改元数据：不需要 key，密文不动
        store.update_account(id, &AccountPatch { label: Some("renamed".into()), enabled: Some(false), notes: Some("n".into()), ..Default::default() }, None, &[], &[], 2000).unwrap();
        let row = store.get_account(id).unwrap().unwrap();
        assert_eq!((row.label.as_str(), row.enabled, row.notes.as_str(), row.updated_at), ("renamed", false, "n", 2000));
        assert_eq!(store.load_secrets(&key, id).unwrap()[0].1.as_str(), SECRET);

        // 换密钥 + 新增槽位 + 删除槽位
        let new_secret = "0x1111111111111111111111111111111111111111111111111111111111111111";
        store
            .update_account(id, &AccountPatch::default(), Some(&key), &[SecretInput { slot: "agent", hint: "…1111", plaintext: new_secret }, SecretInput { slot: "api:4", hint: "…ffff", plaintext: "ffff" }], &[], 3000)
            .unwrap();
        let s = store.load_secrets(&key, id).unwrap();
        assert_eq!(s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect::<Vec<_>>(), vec![("agent", new_secret), ("api:4", "ffff")]);
        store.update_account(id, &AccountPatch::default(), None, &[], &["api:4".to_string()], 4000).unwrap();
        assert_eq!(store.get_account(id).unwrap().unwrap().keys.len(), 1);

        // 写密钥却没给 key：拒绝
        assert!(store.update_account(id, &AccountPatch::default(), None, &[SecretInput { slot: "x", hint: "", plaintext: "y" }], &[], 5000).is_err());

        // 删除账户：密文随之级联删除
        assert!(store.delete_account(id).unwrap());
        assert!(store.get_account(id).unwrap().is_none());
        assert!(!store.delete_account(id).unwrap());
        let left: i64 = store.conn.query_row("SELECT COUNT(*) FROM account_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn duplicate_label_and_failed_create_leaves_nothing() {
        let (mut store, key) = setup();
        store.create_account(Some(&key), &new_account("dup"), &[], 1).unwrap();
        assert!(matches!(store.create_account(Some(&key), &new_account("dup"), &[SecretInput { slot: "agent", hint: "", plaintext: SECRET }], 2), Err(StoreError::LabelTaken(l)) if l == "dup"));
        assert_eq!(store.list_accounts().unwrap().len(), 1);
        let keys: i64 = store.conn.query_row("SELECT COUNT(*) FROM account_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(keys, 0, "失败的创建不能留下孤立密文");
        let id2 = store.create_account(Some(&key), &new_account("other"), &[], 3).unwrap();
        assert!(matches!(store.update_account(id2, &AccountPatch { label: Some("dup".into()), ..Default::default() }, None, &[], &[], 4), Err(StoreError::LabelTaken(_))));
        assert!(matches!(store.update_account(999, &AccountPatch::default(), None, &[], &[], 5), Err(StoreError::NotFound)));
    }

    #[test]
    fn ciphertext_is_bound_to_account_and_slot() {
        let (mut store, key) = setup();
        let a = store.create_account(Some(&key), &new_account("a"), &[SecretInput { slot: "agent", hint: "", plaintext: SECRET }], 1).unwrap();
        let b = store.create_account(Some(&key), &new_account("b"), &[SecretInput { slot: "agent", hint: "", plaintext: "other-secret" }], 1).unwrap();
        // 把 a 的密文拷到 b 上：解密必须失败，不能悄悄把 a 的密钥当成 b 的
        store.conn.execute("UPDATE account_keys SET nonce=(SELECT nonce FROM account_keys WHERE account_id=?1), ct=(SELECT ct FROM account_keys WHERE account_id=?1) WHERE account_id=?2", params![a, b]).unwrap();
        assert!(store.load_secrets(&key, b).is_err());
        assert_eq!(store.load_secrets(&key, a).unwrap()[0].1.as_str(), SECRET);
    }

    #[test]
    fn database_file_never_contains_plaintext_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("moi.db");
        let (h, key) = VaultHeader::create_with(PASS, FAST).unwrap();
        {
            let mut store = Store::open(&path).unwrap();
            store.init_vault(&h).unwrap();
            store.create_account(Some(&key), &new_account("main"), &[SecretInput { slot: "agent", hint: "…cdef", plaintext: SECRET }], 1).unwrap();
            store.insert_audit(1, "account.create", "main", "ok", "127.0.0.1").unwrap();
        }
        // 连同 WAL 一起扫（SQLite 可能还没把页合并回主文件）
        for ext in ["", "-wal"] {
            let p = format!("{}{ext}", path.display());
            let Ok(bytes) = std::fs::read(&p) else { continue };
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("deadbeefcafebabe") && !text.contains(PASS), "{p} 里出现了明文");
        }
        // 重新打开后仍可解密
        let store = Store::open(&path).unwrap();
        let id = store.list_accounts().unwrap()[0].id;
        let key2 = store.vault_header().unwrap().unwrap().unlock(PASS).unwrap();
        assert_eq!(store.load_secrets(&key2, id).unwrap()[0].1.as_str(), SECRET);
    }

    #[cfg(unix)]
    #[test]
    fn database_and_new_data_dir_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("fresh-data");
        let path = data.join("moi.db");
        let store = Store::open(&path).unwrap();
        store.insert_audit(1, "a", "", "", "").unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&path), 0o600);
        for ext in ["-wal", "-shm"] {
            let p = std::path::PathBuf::from(format!("{}{ext}", path.display()));
            if p.exists() {
                assert_eq!(mode(&p) & 0o077, 0, "{} 不能对其他用户可读", p.display());
            }
        }
        // 已有的目录不被改权限
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
        Store::open(&existing.join("moi.db")).unwrap();
        assert_eq!(mode(&existing), 0o755);
    }

    #[test]
    fn migrations_are_idempotent_and_future_versions_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        drop(Store::open(&path).unwrap());
        drop(Store::open(&path).unwrap());
        let c = Connection::open(&path).unwrap();
        c.pragma_update(None, "user_version", 99i64).unwrap();
        drop(c);
        assert!(matches!(Store::open(&path), Err(StoreError::Data(_))));
    }

    /// 从旧版本数据库升级：已有的账户 / 密文 / 目录数据原样保留，新表建出来，再开一次是空操作
    #[test]
    fn an_old_database_upgrades_in_place_and_keeps_its_data() {
        for old in 1..MIGRATIONS.len() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("old.db");
            {
                let c = Connection::open(&path).unwrap();
                for (idx, sql) in MIGRATIONS[..old].iter().enumerate() {
                    if idx == 15 {
                        let _ = c.execute_batch("ALTER TABLE strategies ADD COLUMN kind TEXT NOT NULL DEFAULT 'spread_arb';");
                    }
                    c.execute_batch(sql).unwrap();
                }
                c.pragma_update(None, "user_version", old as i64).unwrap();
                c.execute("INSERT INTO accounts (exchange, label, network, params_json, created_at, updated_at) VALUES ('hyperliquid','老账户','mainnet','{\"address\":\"0xabc\"}',1,1)", []).unwrap();
            }
            let s = Store::open(&path).unwrap();
            let accounts = s.list_accounts().unwrap();
            assert_eq!(accounts.iter().map(|a| a.label.as_str()).collect::<Vec<_>>(), vec!["老账户"], "从 v{old} 升级后账户还在");
            let v: i64 = s.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
            assert_eq!(v as usize, MIGRATIONS.len());
            // 每个版本加的表都能用
            assert!(s.list_bot_lives().unwrap().is_empty() && s.list_backtest_jobs(None, 1).unwrap().is_empty() && s.list_bots().unwrap().is_empty());
            assert!(s.list_strategies(true).unwrap().is_empty() && s.list_pairs().unwrap().is_empty());
            assert!(s.get_user_by_name("admin").unwrap().is_none());
            drop(s);
            drop(Store::open(&path).unwrap());
        }
    }

    #[test]
    fn v15_migrates_spread_risk_fields_from_global_risk_into_existing_templates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v14.db");
        {
            let c = Connection::open(&path).unwrap();
            for sql in &MIGRATIONS[..14] {
                c.execute_batch(sql).unwrap();
            }
            c.pragma_update(None, "user_version", 14i64).unwrap();
            c.execute(
                "INSERT INTO risk_settings (id, limits_json, version, kill_level, updated_at) VALUES (1, ?, 3, 0, 100)",
                [r#"{"max_pair_notional_usd":3333.0,"max_total_notional_usd":15000.0,"max_net_delta_usd":180.0,"max_net_delta_frac":0.03,"max_leg_leverage":4.0,"margin_warn":0.45,"margin_no_open":0.55,"margin_reduce":0.7,"daily_loss_frac":0.02,"stop_floor_bp":28.0,"stop_sigma_mult":5.0,"stop_cooldown_ms":600000,"stop_confirm_ms":1500,"trade_loss_mult":2.5,"edge_ewma_window":40.0,"edge_degrade_below":0.4,"edge_disable_below":0.15,"edge_degrade_mult":1.8,"edge_min_samples":8}"#],
            ).unwrap();
            c.execute(
                "INSERT INTO strategies (name, note, params_json, version, archived, created_at, updated_at) VALUES ('old_tpl', '', ?, 1, 0, 100, 100)",
                [r#"{"strategy":{"u_usd":500.0},"trade":{"p0_bp":8.0}}"#],
            ).unwrap();
        }
        let s = Store::open(&path).unwrap();
        let st = s.list_strategies(true).unwrap();
        let p: serde_json::Value = serde_json::from_str(&st[0].params_json).unwrap();
        assert_eq!(p["trade"]["delta_neutral"]["max_pair_notional_usd"], serde_json::json!(3333.0));
        assert_eq!(p["trade"]["delta_neutral"]["max_net_delta_usd"], serde_json::json!(180.0));
        assert_eq!(p["trade"]["stop_edge"]["stop_floor_bp"], serde_json::json!(28.0));
        assert_eq!(p["trade"]["stop_edge"]["edge_min_samples"], serde_json::json!(8));
        let rs = s.get_risk_settings().unwrap().unwrap();
        let rj: serde_json::Value = serde_json::from_str(&rs.limits_json).unwrap();
        assert_eq!(rj["max_total_notional_usd"], serde_json::json!(15000.0));
        assert!(rj.get("max_pair_notional_usd").is_none());
        assert!(rj.get("stop_floor_bp").is_none());
    }

    #[test]
    fn v16_supports_strategy_kind_bot_targets_and_bot_state() {
        let mut s = Store::open_memory().unwrap();
        let st = s.create_strategy_with_kind("dir_1", "方向性", "directional", "{}", "admin", "init", 100).unwrap();
        assert_eq!(st.kind, "directional");
        let bot = s
            .create_bot(
                &NewBot {
                    name: "dir_bot".into(),
                    note: "".into(),
                    strategy_id: st.id,
                    mode: "paper".into(),
                    algo: "e1".into(),
                    first_leg: "leg_a".into(),
                    paper_cfg_json: "{}".into(),
                    sizing_json: "".into(),
                },
                &[],
                100,
            )
            .unwrap();
        s.set_bot_targets(
            bot.id,
            &[BotTargetInput {
                target_type: "market".into(),
                target_id: 42,
                session_kind: "24x7".into(),
                enabled: true,
                overrides_json: "{}".into(),
            }],
        )
        .unwrap();
        let targets = s.list_bot_targets(bot.id).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!((targets[0].target_type.as_str(), targets[0].target_id), ("market", 42));
        s.save_bot_state(bot.id, "directional", 200, r#"{"positions":[]}"#).unwrap();
        let state = s.load_bot_state(bot.id).unwrap().unwrap();
        assert_eq!((state.strategy_kind.as_str(), state.ts), ("directional", 200));
        s.clear_bot_state(bot.id).unwrap();
        assert!(s.load_bot_state(bot.id).unwrap().is_none());
    }

    #[test]
    fn last_check_and_audit() {
        let (mut store, key) = setup();
        let id = store.create_account(Some(&key), &new_account("a"), &[], 1).unwrap();
        assert!(store.get_account(id).unwrap().unwrap().last_check.is_none());
        store.set_last_check(id, 99, true, r#"[{"name":"x"}]"#).unwrap();
        assert_eq!(store.get_account(id).unwrap().unwrap().last_check, Some(LastCheck { at: 99, ok: true, json: r#"[{"name":"x"}]"#.into() }));
        assert!(matches!(store.set_last_check(404, 1, true, "[]"), Err(StoreError::NotFound)));
        for i in 0..3 {
            store.insert_audit(i, "a", "t", "d", "r").unwrap();
        }
        let rows = store.list_audit(2).unwrap();
        assert_eq!(rows.iter().map(|r| r.ts).collect::<Vec<_>>(), vec![2, 1], "最新的在前");
    }
}
