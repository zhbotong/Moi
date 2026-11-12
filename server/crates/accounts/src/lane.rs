//! lane：交易通道配置与分配器（从 Top 迁入）。
//!
//! 一条 lane = 一对账户（Hyperliquid 侧 + Lighter 侧）+ 费率档位 + 算法偏好。
//! 这里只放纯数据与打分逻辑，不含任何密钥；密钥在 vault 里，由运行时在实盘启动时按需读取。

use crate::LighterTier;
use moi_core::trade::LaneId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Algo {
    E1,
    E2,
    E3,
    E3b,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FirstLeg {
    Hyperliquid,
    Lighter,
    Auto,
}

/// 令牌桶的归属者：Lighter 按 L1 地址、Hyperliquid 按签名者地址。同一归属者下的 lane 共享一个桶。
pub type OwnerId = u16;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaneCfg {
    pub id: LaneId,
    pub name: String,
    /// 账户组（共享风险预算）
    pub group: u16,
    pub tier: LighterTier,
    #[serde(default = "default_algo")]
    pub algo: Algo,
    #[serde(default = "default_first_leg")]
    pub first_leg: FirstLeg,
    pub enabled: bool,
    /// Hyperliquid 侧：主/子账户地址与签名者（agent）地址；Lighter 侧：L1 地址与 account_index。仅标识用，不含密钥。
    pub hl_account: String,
    pub hl_signer: String,
    pub lighter_l1: String,
    pub lighter_account_index: i64,
    /// 令牌桶归属者
    pub bucket_hl: OwnerId,
    pub bucket_lighter: OwnerId,
}
fn default_algo() -> Algo {
    Algo::E1
}
fn default_first_leg() -> FirstLeg {
    FirstLeg::Hyperliquid
}

/// 分配器输入：lane 的实时状态
#[derive(Clone, Debug, Default)]
pub struct LaneStats {
    pub frozen: bool,
    /// 两边保证金余量占权益的比例（取较小者），0..1
    pub margin_headroom: f64,
    /// 两边令牌桶填充比例（取较小者），0..1
    pub token_ratio: f64,
    /// 该 lane 在该品种上的名义额 / 单 lane 单品种上限，0..1
    pub concentration: f64,
    /// 近期失败惩罚，0..1
    pub recent_fail: f64,
    /// 开仓后账户保证金使用率不超过 60% 所需的可用保证金是否足够
    pub margin_ok: bool,
}

pub fn lane_supports(cfg: &LaneCfg, algo: Algo) -> bool {
    match algo {
        Algo::E3b => cfg.tier == LighterTier::Premium,
        _ => cfg.algo == algo || algo == Algo::E1,
    }
}

/// 3.3：硬过滤 + 评分 `0.4·保证金余量 + 0.3·令牌余量 − 0.2·集中度 − 0.1·近期失败`，由高到低。
pub fn rank_lanes(cfgs: &[LaneCfg], stats: &HashMap<LaneId, LaneStats>, algo: Algo) -> Vec<(LaneId, f64)> {
    let mut v: Vec<(LaneId, f64)> = cfgs
        .iter()
        .filter(|c| c.enabled && lane_supports(c, algo))
        .filter_map(|c| {
            let s = stats.get(&c.id)?;
            if s.frozen || !s.margin_ok || s.token_ratio <= 0.0 {
                return None;
            }
            let score = 0.4 * s.margin_headroom + 0.3 * s.token_ratio - 0.2 * s.concentration - 0.1 * s.recent_fail;
            Some((c.id, score))
        })
        .collect();
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
    v
}


#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(id: u16, tier: LighterTier) -> LaneCfg {
        LaneCfg {
            id: LaneId(id), name: format!("l{id}"), group: 0, tier, algo: Algo::E1, first_leg: FirstLeg::Hyperliquid, enabled: true,
            hl_account: String::new(), hl_signer: String::new(), lighter_l1: String::new(), lighter_account_index: 0,
            bucket_hl: id, bucket_lighter: id,
        }
    }

    #[test]
    fn allocator_filters_and_scores() {
        let cfgs = vec![cfg(0, LighterTier::Standard), cfg(1, LighterTier::Premium), cfg(2, LighterTier::Standard)];
        let mut st = HashMap::new();
        st.insert(LaneId(0), LaneStats { margin_headroom: 0.8, token_ratio: 0.9, concentration: 0.1, recent_fail: 0.0, margin_ok: true, frozen: false });
        st.insert(LaneId(1), LaneStats { margin_headroom: 0.5, token_ratio: 0.9, concentration: 0.0, recent_fail: 0.0, margin_ok: true, frozen: false });
        st.insert(LaneId(2), LaneStats { margin_headroom: 0.9, token_ratio: 0.9, concentration: 0.0, recent_fail: 0.0, margin_ok: true, frozen: true });
        // E1：冻结的 lane 被过滤，lane0 得分更高
        let r = rank_lanes(&cfgs, &st, Algo::E1);
        assert_eq!(r.iter().map(|x| x.0 .0).collect::<Vec<_>>(), vec![0, 1]);
        // E3b：只有 Premium
        let r = rank_lanes(&cfgs, &st, Algo::E3b);
        assert_eq!(r.iter().map(|x| x.0 .0).collect::<Vec<_>>(), vec![1]);
        // 保证金不足的 lane 被过滤
        st.get_mut(&LaneId(0)).unwrap().margin_ok = false;
        assert_eq!(rank_lanes(&cfgs, &st, Algo::E1).len(), 1);
    }
}
