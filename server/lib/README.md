# server/lib · Lighter 签名库

`lighter-signer-linux.so` 是 Lighter 官方 [`lighter-go`](https://github.com/elliottech/lighter-go) 编译出来的共享库。
moid 通过 FFI 加载它，用 API 私钥给 Lighter 的下单 / 撤单 / 鉴权令牌签名（项目里没有自己实现这套签名：必须和官方逐字节一致，见 `crates/venue-lighter/src/signer.rs`）。
不加载它，Lighter 账户就只做只读校验（查账户、查 nonce），不检查 API 私钥能不能签名，实盘预检也会直接失败。

| 项 | 值 |
| --- | --- |
| 源码 | `github.com/elliottech/lighter-go` **v1.0.10**（Apache-2.0，许可证见同目录 `LICENSE-lighter-go`） |
| 构建 | Go 1.27.2 · linux/amd64 · `CGO_ENABLED=1 go build -buildmode=c-shared -trimpath ./sharedlib/main.go` |
| 校验和 | `lighter-signer-linux.so.sha256`（`sha256sum -c` 核对） |
| 依赖 | 只依赖 libc（Go 运行时静态链接在里面），和线上同为 Ubuntu 24.04 / x86_64，本机构建的可以直接用 |
| 导出符号 | `GenerateAPIKey` `CreateClient` `SignCreateOrder` `SignCancelOrder` `CreateAuthToken` |

## 怎么用

`moi.toml` 里 `[lighter] signer_lib` 指向它。相对路径按配置文件所在目录解析，所以开发和线上用同一个写法：

```toml
[lighter]
signer_lib = "../lib/lighter-signer-linux.so"   # 开发：server/config/ → server/lib/；线上：/opt/moi/config/ → /opt/moi/lib/
```

加载成功后日志里有 `Lighter 签名库 …: Loaded`，「账户管理」里「校验连接」的「签名库」一项会真正检查私钥能否签名。
**加载它不会打开实盘**——实盘总闸 `allow_live` 是另一回事，仍然只能改配置文件。库里带一个 Go 运行时，加载后卸不掉（moid 会把 `GOMAXPROCS` 限成 1）。

## 验证

```bash
# 校验和
cd server/lib && sha256sum -c lighter-signer-linux.so.sha256
# 和官方库做一次真实的签名往返（下单 / 撤单 / 鉴权令牌，平均耗时）
cd server && LIGHTER_SIGNER_LIB=$PWD/lib/lighter-signer-linux.so cargo test --offline -p moi-venue-lighter -- --ignored --nocapture ffi_roundtrip
```

注意：往返测试只证明库能加载、能签出格式正确的交易体；**交易所是否接受这些签名，还没在真实账户上验证过**（README「状态说明」）。

## 重新构建

升级 lighter-go 版本或换机器时用 `scripts/build-signer.sh`（会同时更新校验和）。构建完记得改上面表格里的版本和 Go 版本。
