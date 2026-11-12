//! 连接校验：对一个账户逐项检查，返回清单 `[{name, status, detail}]`。
//!
//! 状态：`ok` 通过；`warn` 能用但有疑点；`fail` 不可用；`skip` 无法确认（接口形状不符预期、未配置签名库等），
//! **`skip` 不算失败**。每一步有独立超时，一步失败不影响后面的步骤。
//!
//! 诚实声明：交易与私有路径沿用 Top 的状态——只在本地 mock 上验证过，从未在真实交易所上跑过。
//! 下面标了「未经真实交易所验证」的检查，其接口行为需要用真实账户确认。

use crate::exchanges::{self, Exchange};
use crate::model::{HlParams, LtParams};
use crate::signers::{SignerFactory, SignerStatus};
use moi_store::AccountRow;
use moi_venue_hl::exchange::{AccountMode, HlInfo};
use moi_venue_hl::sign::HlSigner;
use moi_venue_lighter::signer::KeyRef;
use moi_venue_lighter::trade::LighterRest;
use serde::Serialize;
use std::future::Future;
use std::time::Duration;
use zeroize::Zeroizing;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
}

fn check(name: impl Into<String>, status: Status, detail: impl Into<String>) -> Check {
    Check { name: name.into(), status, detail: detail.into() }
}

/// 没有 `fail` 就算通过
pub fn passed(checks: &[Check]) -> bool {
    !checks.iter().any(|c| c.status == Status::Fail)
}

/// 给一步网络调用套上超时，并把超时、网络错误统一成文字
pub(crate) async fn step<T>(fut: impl Future<Output = anyhow::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(STEP_TIMEOUT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(_) => Err(format!("超时（{} 秒无响应）", STEP_TIMEOUT.as_secs())),
    }
}

pub struct Ctx<'a> {
    pub http: &'a reqwest::Client,
    pub signers: &'a dyn SignerFactory,
}

pub async fn run(ctx: &Ctx<'_>, row: &AccountRow, secrets: &[(String, Zeroizing<String>)]) -> Vec<Check> {
    match Exchange::parse(&row.exchange) {
        Some(Exchange::Hyperliquid) => verify_hl(ctx, row, secrets).await,
        Some(Exchange::Lighter) => verify_lt(ctx, row, secrets).await,
        None => vec![check("交易所", Status::Fail, "不支持的交易所")],
    }
}

fn usd(x: f64) -> String {
    format!("${x:.2}")
}

// ---------------------------------------------------------------- Hyperliquid

async fn verify_hl(ctx: &Ctx<'_>, row: &AccountRow, secrets: &[(String, Zeroizing<String>)]) -> Vec<Check> {
    let mut out = Vec::new();
    let Ok(p) = serde_json::from_str::<HlParams>(&row.params_json) else {
        return vec![check("账户参数", Status::Fail, "数据库里的参数无法解析")];
    };
    let rest = match exchanges::resolve_rest(Exchange::Hyperliquid, &row.network, row.rest_url.as_deref()) {
        Ok(r) => r,
        Err(m) => return vec![check("REST 地址", Status::Fail, m)],
    };

    // 1. agent 私钥：离线检查，不联网
    let mut agent: Option<String> = None;
    match secrets.iter().find(|(s, _)| s == "agent") {
        None => out.push(check("agent 私钥", Status::Warn, "没有保存 agent 私钥：可以查看账户，但不能交易")),
        Some((_, key)) => match HlSigner::from_hex(key, true) {
            Err(_) => out.push(check("agent 私钥", Status::Fail, "保存的私钥无法解析（可能已损坏）")),
            Ok(s) => {
                let a = s.address();
                if a == p.address {
                    out.push(check("agent 私钥", Status::Fail, "这把私钥就是账户地址本身（主钱包私钥）。请删掉它，只保留 agent 私钥"));
                } else {
                    out.push(check("agent 私钥", Status::Ok, format!("格式正确，agent 地址 {a}")));
                    agent = Some(a);
                }
            }
        },
    }

    let info = HlInfo::new(ctx.http.clone(), &rest, &p.address);

    // 2. 账户状态：必须用主 / 子账户地址查，用 agent 地址会得到一个空账户
    let dex = p.dex.as_deref().unwrap_or("");
    match step(info.account(dex)).await {
        Ok(s) if matches!(s.mode, AccountMode::Other(_)) => out.push(check(
            "账户状态",
            Status::Warn,
            format!(
                "账户是{}，Moi 还没有适配：下面的权益只是 perp 侧的读数，可能偏低甚至为 0（权益 {} · 保证金占用 {} · {} 个持仓）。目前只支持标准账户和统一账户",
                s.mode.label(),
                usd(s.equity_usd),
                usd(s.margin_used_usd),
                s.positions.len()
            ),
        )),
        Ok(s) if s.equity_usd == 0.0 && s.positions.is_empty() => out.push(check(
            "账户状态",
            Status::Warn,
            if s.mode == AccountMode::Unified {
                "能查询，是统一账户，但现货 USDC 为 0 且没有持仓。请确认地址是主 / 子账户地址（不是 agent 地址），钱在这个地址的现货里".to_string()
            } else {
                "能查询，但权益为 0 且没有持仓。请确认地址是主 / 子账户地址（不是 agent 地址），以及 dex 填对了；钱如果在主账户或现货里，需要先转进这个 dex".to_string()
            },
        )),
        Ok(s) => out.push(check(
            "账户状态",
            Status::Ok,
            format!("{} · 权益 {} · 保证金占用 {} · {} 个持仓", s.mode.label(), usd(s.equity_usd), usd(s.margin_used_usd), s.positions.len()),
        )),
        Err(e) => out.push(check("账户状态", Status::Fail, e)),
    }

    // 3. 请求额度
    match step(info.rate_limit()).await {
        Ok((used, cap)) => out.push(check("请求额度", Status::Ok, format!("已用 {used} / {cap}"))),
        Err(e) => out.push(check("请求额度", Status::Warn, e)),
    }

    // 4. agent 是否仍被授权（未经真实交易所验证：`extraAgents` 的响应形状按文档推测）
    match (&agent, &p.vault_address) {
        (None, _) => out.push(check("agent 授权", Status::Skip, "没有可检查的 agent")),
        (Some(_), Some(_)) => out.push(check("agent 授权", Status::Skip, "使用子账户 / vault 交易时，agent 是在主账户名下授权的，无法用这个地址确认")),
        (Some(a), None) => match step(info.extra_agents()).await {
            Ok(Some(list)) => match list.iter().find(|x| &x.address == a) {
                None => out.push(check("agent 授权", Status::Fail, "该 agent 不在这个账户的已授权列表里（可能已过期或被撤销，需要主账户重新 approveAgent）")),
                Some(x) if x.valid_until_ms.is_some_and(|t| t < moi_core::now_wall_ms()) => out.push(check("agent 授权", Status::Fail, "授权已过期，需要主账户重新 approveAgent")),
                Some(_) => out.push(check("agent 授权", Status::Ok, "该 agent 在已授权列表里")),
            },
            Ok(None) => out.push(check("agent 授权", Status::Skip, "接口返回的格式无法识别，无法确认（未经真实交易所验证）")),
            Err(e) => out.push(check("agent 授权", Status::Skip, format!("查询失败，无法确认：{e}"))),
        },
    }
    out
}

// ---------------------------------------------------------------- Lighter

async fn verify_lt(ctx: &Ctx<'_>, row: &AccountRow, secrets: &[(String, Zeroizing<String>)]) -> Vec<Check> {
    let mut out = Vec::new();
    let Ok(p) = serde_json::from_str::<LtParams>(&row.params_json) else {
        return vec![check("账户参数", Status::Fail, "数据库里的参数无法解析")];
    };
    let rest = match exchanges::resolve_rest(Exchange::Lighter, &row.network, row.rest_url.as_deref()) {
        Ok(r) => r,
        Err(m) => return vec![check("REST 地址", Status::Fail, m)],
    };
    let chain_id = exchanges::resolve_chain_id(&row.network, p.chain_id);

    // 1. 签名库
    let signer = ctx.signers.shared();
    match ctx.signers.status() {
        SignerStatus::NotConfigured => out.push(check("签名库", Status::Skip, "没有配置 lighter_signer_lib：只做只读校验，不检查私钥能否签名")),
        SignerStatus::Missing(e) => out.push(check("签名库", Status::Warn, format!("配置了签名库但加载失败：{e}"))),
        SignerStatus::Loaded => out.push(check("签名库", Status::Ok, "官方签名库已加载")),
    }

    // 2. 账户（按 account_index 公开查询）
    let client = LighterRest::new(ctx.http.clone(), &rest);
    match step(client.account(p.account_index)).await {
        Err(e) => out.push(check("账户状态", Status::Fail, e)),
        Ok(s) => {
            let summary = format!("权益 {} · 保证金占用 {} · {} 个持仓", usd(s.margin.equity_usd), usd(s.margin.margin_used_usd), s.positions.len());
            match (&p.l1_address, &s.l1_address) {
                (Some(want), Some(got)) if want != got => out.push(check("账户状态", Status::Fail, format!("账户存在，但它绑定的 L1 地址（{got}）和填写的不一致"))),
                _ => out.push(check("账户状态", Status::Ok, summary)),
            }
        }
    }

    // 3. 每把 API key
    let mut keys: Vec<(u8, &Zeroizing<String>)> = secrets.iter().filter_map(|(slot, k)| Some((slot.strip_prefix("api:")?.parse().ok()?, k))).collect();
    keys.sort_by_key(|k| k.0);
    if keys.is_empty() {
        out.push(check("API key", Status::Warn, "没有保存 API 私钥：可以查看账户，但不能交易"));
    }
    for (idx, key) in keys {
        let kref = KeyRef { api_key_index: idx, account_index: p.account_index };
        // nextNonce 对未注册 key 的行为未经真实交易所验证：失败时提示可能原因，而不是断言
        match step(client.next_nonce(kref)).await {
            Ok(n) => out.push(check(format!("API key #{idx} · nextNonce"), Status::Ok, format!("下一个 nonce = {n}"))),
            Err(e) => out.push(check(format!("API key #{idx} · nextNonce"), Status::Fail, format!("{e}（可能这把 key 还没有在交易所注册；该接口对未注册 key 的行为未经真实交易所验证）"))),
        }
        if let (Some(signer), Ok(chain_id)) = (signer, chain_id.clone()) {
            let (rest, key) = (rest.clone(), key.clone());
            let job = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let mut s = signer.lock();
                s.register_key(&rest, chain_id, kref, &key)?;
                s.auth_token(kref, moi_core::now_wall_ms() / 1000 + 300)?;
                Ok(())
            });
            let name = format!("API key #{idx} · 本地签名");
            match step(async { job.await.map_err(|e| anyhow::anyhow!("签名任务异常: {e}"))? }).await {
                Ok(()) => out.push(check(name, Status::Ok, "私钥格式正确，签名库可以生成鉴权令牌（只证明本地可用，不证明已在交易所注册）")),
                Err(e) => out.push(check(name, Status::Fail, e)),
            }
        } else if signer.is_some() {
            out.push(check(format!("API key #{idx} · 本地签名"), Status::Skip, "自定义网络没有填 chain_id，无法签名"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_means_no_fail() {
        assert!(passed(&[check("a", Status::Ok, ""), check("b", Status::Warn, ""), check("c", Status::Skip, "")]));
        assert!(!passed(&[check("a", Status::Ok, ""), check("b", Status::Fail, "")]));
        assert!(passed(&[]));
    }

    #[test]
    fn status_serialises_lowercase() {
        assert_eq!(serde_json::to_string(&Status::Skip).unwrap(), "\"skip\"");
    }
}
