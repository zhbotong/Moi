//! 登录用户（迁移 v7）。目前只有一个管理员，但表按多用户设计。
//!
//! 库里只有口令的 argon2id 哈希（格式见 `moi_accounts::secret`），没有明文；用户名不区分大小写。
//! 会话不落库：它们只在 moid 进程内存里，重启后需要重新登录。

use crate::{Result, Store, StoreError};
use rusqlite::{params, OptionalExtension};

pub(crate) const SCHEMA_V7: &str = "
CREATE TABLE users (
  id            INTEGER PRIMARY KEY,
  username      TEXT NOT NULL UNIQUE COLLATE NOCASE,
  password_hash TEXT NOT NULL,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL
);
";

/// 内置管理员的用户名
pub const ADMIN_USERNAME: &str = "admin";

#[derive(Debug, Clone, PartialEq)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub updated_at: i64,
}

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserRow> {
    Ok(UserRow { id: r.get(0)?, username: r.get(1)?, password_hash: r.get(2)?, updated_at: r.get(3)? })
}

impl Store {
    /// 用户表是空的就建出管理员（口令哈希由调用方给）。返回这次是否新建了。已有任何用户时什么都不做——
    /// 管理员改过的口令不会被默认值覆盖回去。
    pub fn ensure_admin(&self, password_hash: &str, now_ms: i64) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT INTO users (username, password_hash, created_at, updated_at)
             SELECT ?1, ?2, ?3, ?3 WHERE NOT EXISTS (SELECT 1 FROM users)",
            params![ADMIN_USERNAME, password_hash, now_ms],
        )?;
        Ok(n > 0)
    }

    pub fn get_user_by_name(&self, username: &str) -> Result<Option<UserRow>> {
        Ok(self.conn.query_row("SELECT id, username, password_hash, updated_at FROM users WHERE username = ?1", params![username], row_of).optional()?)
    }

    pub fn get_user(&self, id: i64) -> Result<Option<UserRow>> {
        Ok(self.conn.query_row("SELECT id, username, password_hash, updated_at FROM users WHERE id = ?1", params![id], row_of).optional()?)
    }

    /// 改口令。只写哈希；会话的失效由上层处理
    pub fn set_user_password_hash(&self, id: i64, password_hash: &str, now_ms: i64) -> Result<()> {
        match self.conn.execute("UPDATE users SET password_hash = ?2, updated_at = ?3 WHERE id = ?1", params![id, password_hash, now_ms])? {
            0 => Err(StoreError::NotFound),
            _ => Ok(()),
        }
    }

    /// 命令行重置口令（`moid reset-admin-password`）：管理员不在就建出来，在就改口令
    pub fn upsert_admin_password(&self, password_hash: &str, now_ms: i64) -> Result<()> {
        match self.get_user_by_name(ADMIN_USERNAME)? {
            Some(u) => self.set_user_password_hash(u.id, password_hash, now_ms),
            None => {
                self.conn.execute(
                    "INSERT INTO users (username, password_hash, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
                    params![ADMIN_USERNAME, password_hash, now_ms],
                )?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_is_seeded_once_and_a_changed_password_is_never_overwritten() {
        let s = Store::open_memory().unwrap();
        assert!(s.ensure_admin("h1", 1).unwrap());
        assert!(!s.ensure_admin("h2", 2).unwrap(), "已有用户：不再新建");
        let u = s.get_user_by_name("admin").unwrap().unwrap();
        assert_eq!((u.password_hash.as_str(), u.updated_at), ("h1", 1));
        // 用户名不区分大小写
        assert_eq!(s.get_user_by_name("ADMIN").unwrap().unwrap().id, u.id);
        assert!(s.get_user_by_name("root").unwrap().is_none());
        s.set_user_password_hash(u.id, "h3", 5).unwrap();
        assert!(!s.ensure_admin("h1", 9).unwrap());
        assert_eq!(s.get_user(u.id).unwrap().unwrap().password_hash, "h3", "重启（再次 ensure）不会把改过的口令换回默认值");
        assert!(matches!(s.set_user_password_hash(404, "x", 1), Err(StoreError::NotFound)));
    }

    #[test]
    fn reset_creates_a_missing_admin_and_updates_an_existing_one() {
        let s = Store::open_memory().unwrap();
        s.upsert_admin_password("a", 1).unwrap();
        assert_eq!(s.get_user_by_name("admin").unwrap().unwrap().password_hash, "a");
        s.upsert_admin_password("b", 2).unwrap();
        let u = s.get_user_by_name("admin").unwrap().unwrap();
        assert_eq!((u.password_hash.as_str(), u.updated_at), ("b", 2));
    }
}
