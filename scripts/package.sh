#!/usr/bin/env bash
# 打包一份可以直接部署的发布包：moid 二进制（前端已内嵌）+ Lighter 签名库 + 配置样例 + systemd / Caddy 文件 + 安装说明 + 校验和。
#
# 用法：
#   scripts/package.sh                 # 先构建前端和后端（release），再打包
#   SKIP_BUILD=1 scripts/package.sh    # 只打包，用现成的构建产物（会检查二进制里嵌的是不是当前的前端）
#
# 产物：release/moi-<UTC 时间>/ 和同名 .tar.gz。这个脚本只在本机打包：不连服务器、不部署任何东西。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [[ -z "${SKIP_BUILD:-}" ]]; then
  pnpm build                                          # 类型检查 + 前端构建 + CSP 哈希检查
  touch server/crates/api/src/assets.rs               # 前端是编译时嵌进二进制的：逼 cargo 重新嵌一遍
  (cd server && cargo build --release --offline -p moid)
fi

BIN="server/target/release/moid"
LIB="server/lib/lighter-signer-linux.so"
[[ -x "$BIN" ]] || { echo "没有 $BIN：先去掉 SKIP_BUILD 构建一次" >&2; exit 1; }
[[ -f "$LIB" ]] || { echo "没有 $LIB：先跑 scripts/build-signer.sh" >&2; exit 1; }
(cd server/lib && sha256sum -c lighter-signer-linux.so.sha256 >/dev/null) || { echo "签名库校验和对不上：$LIB 被改过？" >&2; exit 1; }

# 二进制里嵌的必须是 dist/ 里当前这套前端，否则就是把旧界面打进了新包
for f in dist/assets/index-*; do
  grep -aqF "$(basename "$f")" "$BIN" || { echo "二进制里没有嵌入 $(basename "$f")：前端比二进制新，去掉 SKIP_BUILD 重新构建" >&2; exit 1; }
done

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
PKG="release/moi-$STAMP"
mkdir -p "$PKG/lib" "$PKG/config" "$PKG/deploy" "$PKG/scripts"
install -m 755 "$BIN" "$PKG/moid"
install -m 644 "$LIB" "$LIB.sha256" server/lib/LICENSE-lighter-go "$PKG/lib/"
install -m 644 deploy/moi.toml "$PKG/config/moi.toml.example"
install -m 644 deploy/moi.service deploy/moi-caddy.service deploy/Caddyfile "$PKG/deploy/"
install -m 755 scripts/analyze-execution.py "$PKG/scripts/"

cat > "$PKG/INSTALL.txt" <<'EOF'
Moi 发布包 · 安装说明（线上布局见项目 README「生产部署」）

包里有：
  moid                          后端二进制（前端已内嵌）
  lib/lighter-signer-linux.so   Lighter 官方签名库（Apache-2.0，许可证和校验和在同目录）
  config/moi.toml.example       配置样例（和线上 /opt/moi/config/moi.toml 同款）
  deploy/                       moi.service / moi-caddy.service / Caddyfile
  scripts/analyze-execution.py   只读分析 Bot 的 IOC 执行记录与候选容忍值
  SHA256SUMS  VERSION.txt

服务器上放哪（和 moi.service 里写的一致）：
  /opt/moi/moid
  /opt/moi/lib/lighter-signer-linux.so
  /opt/moi/config/moi.toml       ← 已经有的话**不要覆盖**，只对照样例补缺的键
  /etc/systemd/system/moi.service

更新一台已经在跑的服务器：
  1) 解压后先核对：  sha256sum -c SHA256SUMS
  2) 备份旧二进制：  cp -p /opt/moi/moid /opt/moi/moid.prev
  3) 上传并安装：    install -m 755 moid /opt/moi/moid
                     install -d /opt/moi/lib && install -m 644 lib/lighter-signer-linux.so /opt/moi/lib/
                     （moi.service 有变化再装：install -m 644 deploy/moi.service /etc/systemd/system/ && systemctl daemon-reload）
  4) 要启用签名库：在 /opt/moi/config/moi.toml 的 [lighter] 里写
                       signer_lib = "../lib/lighter-signer-linux.so"
                     （相对配置文件所在目录；留空 = 只读校验）。加载签名库不会打开实盘，allow_live 仍是单独的总闸
  5) 重启：          systemctl restart moi      （会让所有登录会话失效，Bot 回到暂停；重启前先看有没有实盘 Bot 在跑）
  6) 看日志：        journalctl -u moi -n 30     应有「Lighter 签名库 …: Loaded」
  回退：             cp -p /opt/moi/moid.prev /opt/moi/moid && systemctl restart moi

注意：这个包的签名库没有在真实 Lighter 账户上验证过交易所是否接受签名；实盘路径从未在真实交易所上跑过。
EOF

{
  echo "package  moi-$STAMP"
  echo "moid     $(sha256sum "$BIN" | cut -d' ' -f1)"
  echo "frontend $(cd dist/assets && ls index-* | tr '\n' ' ')"
  echo "signer   $(cut -d' ' -f1 "$LIB.sha256")  (lighter-go，见 lib/ 与 server/lib/README.md)"
} > "$PKG/VERSION.txt"

(cd "$PKG" && find . -type f ! -name SHA256SUMS | sort | xargs sha256sum > SHA256SUMS)
tar -C release -czf "release/moi-$STAMP.tar.gz" "moi-$STAMP"

echo "完成：release/moi-$STAMP.tar.gz（$(du -h "release/moi-$STAMP.tar.gz" | cut -f1)）"
cat "$PKG/VERSION.txt"
