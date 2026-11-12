#!/usr/bin/env bash
# 构建 Lighter 官方签名库（lighter-go 的共享库），放进 server/lib/。
#
# 用法：
#   scripts/build-signer.sh                 # 用默认版本；源码先找 Go 模块缓存，找不到就 git clone
#   LIGHTER_GO_VERSION=v1.0.11 scripts/build-signer.sh
#   LIGHTER_GO_SRC=/path/to/lighter-go scripts/build-signer.sh   # 直接用你已有的源码目录
#
# 需要：Go（≥ lighter-go 的 go.mod 要求）、gcc。构建在临时目录里做，不动源码目录；
# 不会联网下载 Go 工具链（GOTOOLCHAIN=local）；依赖先从本机模块缓存取，取不到才走 GOPROXY。
set -euo pipefail

VERSION="${LIGHTER_GO_VERSION:-v1.0.10}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/server/lib"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

command -v go >/dev/null || { echo "没有找到 go" >&2; exit 1; }
command -v gcc >/dev/null || { echo "没有找到 gcc（构建共享库需要 CGO）" >&2; exit 1; }

# 1) 源码：显式指定 > Go 模块缓存 > git clone
if [[ -n "${LIGHTER_GO_SRC:-}" ]]; then
  SRC="$LIGHTER_GO_SRC"
else
  CACHE="$(go env GOMODCACHE)/github.com/elliottech/lighter-go@${VERSION}"
  if [[ -d "$CACHE" ]]; then
    SRC="$CACHE"
  else
    echo "模块缓存里没有 lighter-go ${VERSION}，git clone …"
    git clone --depth 1 --branch "$VERSION" https://github.com/elliottech/lighter-go "$WORK/src-clone"
    SRC="$WORK/src-clone"
  fi
fi
[[ -f "$SRC/sharedlib/main.go" ]] || { echo "$SRC 不是 lighter-go 源码目录（没有 sharedlib/main.go）" >&2; exit 1; }

# 2) 拷到临时目录再构建（模块缓存是只读的）
cp -r "$SRC/." "$WORK/build-src"
chmod -R u+w "$WORK/build-src"
cd "$WORK/build-src"
export GOTOOLCHAIN=local CGO_ENABLED=1
# 先试纯离线；缓存不全再放开 GOPROXY
if ! GOFLAGS=-mod=mod GOPROXY=off go build -buildmode=c-shared -trimpath -o build/lighter-signer-linux.so ./sharedlib/main.go 2>/dev/null; then
  echo "离线构建失败，改用 GOPROXY 下载依赖 …"
  GOFLAGS=-mod=mod go build -buildmode=c-shared -trimpath -o build/lighter-signer-linux.so ./sharedlib/main.go
fi

# 3) 放进项目，更新校验和和许可证
mkdir -p "$OUT"
install -m 644 build/lighter-signer-linux.so "$OUT/lighter-signer-linux.so"
[[ -f LICENSE ]] && install -m 644 LICENSE "$OUT/LICENSE-lighter-go"
(cd "$OUT" && sha256sum lighter-signer-linux.so > lighter-signer-linux.so.sha256)

echo "完成：$OUT/lighter-signer-linux.so"
echo "  源码   lighter-go ${VERSION}"
echo "  Go     $(go version)"
echo "  sha256 $(cut -d' ' -f1 "$OUT/lighter-signer-linux.so.sha256")"
echo "记得同步 server/lib/README.md 里的版本信息，并跑一遍往返测试（见那个 README）。"
