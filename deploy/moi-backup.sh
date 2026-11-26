#!/usr/bin/env bash
set -euo pipefail

# Moi SQLite 在线热备脚本：使用 SQLite `.backup`（WAL 安全、原子一致），
# 压缩后校验完整性，仅保留最近 KEEP_COUNT 份快照，权限限制为 0600。

DB_PATH="${MOI_DB_PATH:-/opt/moi/data/moi.db}"
BACKUP_DIR="${MOI_BACKUP_DIR:-/opt/moi/backups}"
KEEP_COUNT="${MOI_BACKUP_KEEP:-48}"

if [[ ! -f "$DB_PATH" ]]; then
    echo "跳过备份：未找到数据库文件 $DB_PATH" >&2
    exit 0
fi

if ! command -v sqlite3 >/dev/null 2>&1; then
    echo "备份失败：未安装 sqlite3，请先执行 apt-get install -y sqlite3" >&2
    exit 1
fi

umask 077
mkdir -p "$BACKUP_DIR"
chmod 700 "$BACKUP_DIR"

TS="$(date -u +%Y%m%dT%H%M%SZ)"
TMP_DB="$(mktemp "${BACKUP_DIR}/.moi-${TS}.XXXXXX.db")"
OUT_GZ="${BACKUP_DIR}/moi-${TS}.db.gz"
trap 'rm -f "$TMP_DB"' EXIT

sqlite3 "$DB_PATH" ".timeout 10000" ".backup '$TMP_DB'"
sqlite3 "$TMP_DB" "PRAGMA quick_check;" | grep -qx "ok"
gzip -c "$TMP_DB" > "${OUT_GZ}.tmp"
gzip -t "${OUT_GZ}.tmp"
chmod 600 "${OUT_GZ}.tmp"
mv -f "${OUT_GZ}.tmp" "$OUT_GZ"

# 仅保留最近 KEEP_COUNT 份
mapfile -t OLD_FILES < <(ls -1t "${BACKUP_DIR}"/moi-*.db.gz 2>/dev/null | tail -n +"$((KEEP_COUNT + 1))")
if (( ${#OLD_FILES[@]} > 0 )); then
    rm -f -- "${OLD_FILES[@]}"
fi

echo "备份完成：$OUT_GZ ($(du -h "$OUT_GZ" | cut -f1))"
