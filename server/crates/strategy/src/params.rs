//! 策略与监控参数（附录 D.1/D.2/D.4 的起步值）。全部可在 `config/arb.toml` 的 `[params]` 里覆盖。

use serde::{Deserialize, Serialize};

use crate::cost::Fees;

/// Lighter 账户等级：定义在 `moi-core`（与 `moi-accounts` 共用同一个类型）。
pub use moi_core::LighterTier;

/// 单品种参数覆写：任意字段为 `None` 时继承策略模板 / Bot 默认值；全空 `{}` 等同完全继承。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PairOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub m_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p_floor_bp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_neg_entry_edge_bp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_margin_cost_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_order_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_position_usd: Option<f64>,
}

impl PairOverrides {
    pub fn is_empty(&self) -> bool {
        self.m_min.is_none()
            && self.p_floor_bp.is_none()
            && self.max_neg_entry_edge_bp.is_none()
            && self.min_margin_cost_ratio.is_none()
            && self.max_order_usd.is_none()
            && self.max_position_usd.is_none()
    }

    pub fn validate(&self) -> Result<(), String> {
        let non_neg = |name: &str, v: Option<f64>| -> Result<(), String> {
            if let Some(x) = v {
                if !x.is_finite() || x < 0.0 {
                    return Err(format!("品种覆写 `{name}` 必须为 ≥ 0 的有限数值"));
                }
            }
            Ok(())
        };
        let pos = |name: &str, v: Option<f64>| -> Result<(), String> {
            if let Some(x) = v {
                if !x.is_finite() || x <= 0.0 {
                    return Err(format!("品种覆写 `{name}` 必须为 > 0 的有限数值"));
                }
            }
            Ok(())
        };
        non_neg("m_min", self.m_min)?;
        non_neg("p_floor_bp", self.p_floor_bp)?;
        non_neg("max_neg_entry_edge_bp", self.max_neg_entry_edge_bp)?;
        non_neg("min_margin_cost_ratio", self.min_margin_cost_ratio)?;
        pos("max_order_usd", self.max_order_usd)?;
        pos("max_position_usd", self.max_position_usd)?;
        if let (Some(o), Some(p)) = (self.max_order_usd, self.max_position_usd) {
            if o > p {
                return Err("品种覆写 `max_order_usd` 不能大于 `max_position_usd`".into());
            }
        }
        Ok(())
    }
}

/// 美股时段（`nyse`）在周末/节假日是否允许开仓。
/// 设为 `on` 时仍保留 NYSE 日历语义：非交易时段继续启用盘外估计器与 Hyperliquid LULD 保护，
/// 避免直接改成 `24x7` 把美股 LULD 带保护一并关掉。
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WeekendOpens {
    #[default]
    Off,
    On,
}

impl WeekendOpens {
    pub fn allows(self) -> bool {
        self == Self::On
    }
}

/// 两家交易所的手续费表（bp，每一笔、每一边；**负数 = 返佣**）。
///
/// 默认值是 Top 设计文档的起步值，**不是你账户的真实费率**：交易所的实际费率取决于 14 天成交量档位、
/// 推荐折扣和做市商计划，要按自己账户的费率改。其中 **Hyperliquid 主 dex 一档**是按公布的基础费率档
/// （taker 0.045%、maker 0.015%）假设的，从来没有对真实账户核实过。
///
/// 这张表同时喂给成本模型（开仓阈值）、平仓盈亏估计、纸面 / 回测的成交手续费和实盘网关的手续费记账，
/// 所以改了它，信号、纸面盈亏和回测结果都会跟着变。实盘网关在启动时读一次，因此这些参数需要重启 Bot 才生效。
/// 缺的字段（旧模板、旧回测快照）取默认值，行为和以前硬编码的完全一样。
/// 旧模板中的 maker 费率仍可读入供通用撮合模型使用，模板只输出可配置的吃单费率。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeeTable {
    /// Hyperliquid HIP-3 dex、growth mode 市场
    #[serde(skip_serializing)]
    pub hl_growth_maker_bp: f64,
    pub hl_growth_taker_bp: f64,
    /// Hyperliquid HIP-3 dex、非 growth 市场
    #[serde(skip_serializing)]
    pub hl_hip3_maker_bp: f64,
    pub hl_hip3_taker_bp: f64,
    /// Hyperliquid 主 dex（原生永续，BTC / ETH…）。没有 growth 模式
    #[serde(skip_serializing)]
    pub hl_main_maker_bp: f64,
    pub hl_main_taker_bp: f64,
    /// Lighter 三个账户档位
    #[serde(skip_serializing)]
    pub lt_standard_maker_bp: f64,
    pub lt_standard_taker_bp: f64,
    #[serde(skip_serializing)]
    pub lt_plus_maker_bp: f64,
    pub lt_plus_taker_bp: f64,
    #[serde(skip_serializing)]
    pub lt_premium_maker_bp: f64,
    pub lt_premium_taker_bp: f64,
}

impl Default for FeeTable {
    fn default() -> Self {
        Self {
            hl_growth_maker_bp: 0.3,
            hl_growth_taker_bp: 0.9,
            hl_hip3_maker_bp: 3.0,
            hl_hip3_taker_bp: 9.0,
            hl_main_maker_bp: 1.5,
            hl_main_taker_bp: 4.5,
            lt_standard_maker_bp: 0.0,
            lt_standard_taker_bp: 0.0,
            lt_plus_maker_bp: 1.5,
            lt_plus_taker_bp: 1.5,
            lt_premium_maker_bp: 1.2,
            lt_premium_taker_bp: 3.5,
        }
    }
}

impl FeeTable {
    /// Hyperliquid 这一腿的费率：主 dex 一档；HIP-3 按是否 growth 分两档
    pub fn hl(&self, growth: bool, main_dex: bool) -> Fees {
        if main_dex {
            Fees { maker_bp: self.hl_main_maker_bp, taker_bp: self.hl_main_taker_bp }
        } else if growth {
            Fees { maker_bp: self.hl_growth_maker_bp, taker_bp: self.hl_growth_taker_bp }
        } else {
            Fees { maker_bp: self.hl_hip3_maker_bp, taker_bp: self.hl_hip3_taker_bp }
        }
    }

    /// Lighter 这一腿的费率：按账户档位
    pub fn lighter(&self, tier: LighterTier) -> Fees {
        match tier {
            LighterTier::Standard => Fees { maker_bp: self.lt_standard_maker_bp, taker_bp: self.lt_standard_taker_bp },
            LighterTier::Plus => Fees { maker_bp: self.lt_plus_maker_bp, taker_bp: self.lt_plus_taker_bp },
            LighterTier::Premium => Fees { maker_bp: self.lt_premium_maker_bp, taker_bp: self.lt_premium_taker_bp },
        }
    }

    /// maker 费率高于 taker 的（成对的名字，给参数校验用）：交易所没有这种费率表，几乎一定是填反了
    pub fn inverted(&self) -> Vec<&'static str> {
        [
            ("Hyperliquid HIP-3 growth", self.hl_growth_maker_bp, self.hl_growth_taker_bp),
            ("Hyperliquid HIP-3 非 growth", self.hl_hip3_maker_bp, self.hl_hip3_taker_bp),
            ("Hyperliquid 主 dex", self.hl_main_maker_bp, self.hl_main_taker_bp),
            ("Lighter Standard", self.lt_standard_maker_bp, self.lt_standard_taker_bp),
            ("Lighter Plus", self.lt_plus_maker_bp, self.lt_plus_taker_bp),
            ("Lighter Premium", self.lt_premium_maker_bp, self.lt_premium_taker_bp),
        ]
        .into_iter()
        .filter(|(_, maker, taker)| maker > taker)
        .map(|(name, _, _)| name)
        .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Params {
    pub lighter_tier: LighterTier,
    /// 手续费表（见 `FeeTable`）
    pub fees: FeeTable,
    /// 单层规模（名义额，美元）
    pub u_usd: f64,
    /// 层数 K
    pub layers: usize,
    /// 开仓最低净利 bp
    pub m_min: f64,
    /// 开仓原始可执行毛价差的最大负值容忍（bp）：当 `e_bp < -max_neg_entry_edge_bp` 时拦截开仓，
    /// 防止 μ 滞后于预言机结构性偏移时以深负毛价差入场。设 `< 0` 可显式关闭。
    pub max_neg_entry_edge_bp: f64,
    /// 开仓边际与可观测往返执行成本（手续费 + 平仓摩擦）的最低倍数；0 表示关闭。
    pub min_margin_cost_ratio: f64,
    /// 层间距 Δ = max(delta_floor, delta_sigma_coef · σ_x)
    pub delta_floor: f64,
    pub delta_sigma_coef: f64,
    /// 延迟风险系数 z_L 与 τ̂（秒，决策→第二腿成交）
    pub z_l: f64,
    pub tau_s: f64,
    /// 对冲失败概率与损失（bp）
    pub p_fail: f64,
    pub l_fail_bp: f64,
    /// 资金费折扣：净收入为正 / 为负
    pub eta_pos: f64,
    pub eta_neg: f64,
    /// 预期持有小时数
    pub h_hold: f64,
    /// 估计器：半衰期（有效采样秒）
    pub hl_a_s: f64,
    pub hl_pi_fast_s: f64,
    pub hl_pi_slow_s: f64,
    pub hl_off_s: f64,
    pub hl_sigma_s: f64,
    pub hl_phi_s: f64,
    pub rho: f64,
    pub w_close: f64,
    pub clip_sigma: f64,
    pub sigma_floor_bp: f64,
    /// 预言机推导的 μ 与纯中间价价差 EWMA 的最大允许偏离（bp）；超出时将 μ 夹紧在 `mid_ewma ± oracle_div_max_bp` 内。0 表示关闭。
    pub oracle_div_max_bp: f64,
    pub warmup_samples: u64,
    pub warmup_rth_secs: f64,
    /// 合理性检查 |x − μ| 上限（bp）
    pub sanity_bp: f64,
    /// 行情新鲜度（毫秒，按“任意消息”算活性）
    pub stale_a_ms: i64,
    pub stale_b_ms: i64,
    /// 深度口径：距最优价 bp 以内，占比上限
    pub depth_slip_bp: f64,
    pub depth_frac: f64,
    /// 开盘后 / 收盘前只平不开的窗口（分钟）
    pub open_close_window_min: u32,
    /// 美股时段（`nyse`）周末/节假日是否允许开仓（保留 LULD 保护与盘外估计器）
    pub weekend_opens: WeekendOpens,
    /// 非交易时段（盘前/盘后/夜盘/允许开仓时的周末）开仓阈值倍数（默认 1.5）
    pub off_hours_threshold_mult: f64,
    /// 非交易时段单笔规模倍数（默认 0.5）
    pub off_hours_size_mult: f64,
    /// 最小名义额（美元）
    pub min_notional_usd: f64,
    /// 非交易时段距 Hyperliquid LULD 带边小于该比例（默认 1%）：该方向不开仓，估计器也丢弃这个采样
    pub luld_edge_frac: f64,
    /// 每边订单簿至少要有几档才算“有行情”（设计文档要求 ≥3；Top 的代码只查非空）。
    /// **不是热更新参数**。`Params::default()` 取 1，这样 Top 带过来的单档夹具测试照常成立；
    /// 实际使用的策略模板由 `moi-trader` 的 `ParamSet::template()` 生成，里面设为 3。
    pub min_book_levels: usize,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            lighter_tier: LighterTier::Standard,
            fees: FeeTable::default(),
            u_usd: 500.0,
            layers: 4,
            m_min: 5.0,
            max_neg_entry_edge_bp: 3.0,
            min_margin_cost_ratio: 1.5,
            delta_floor: 3.0,
            delta_sigma_coef: 0.5,
            z_l: 1.0,
            tau_s: 1.5,
            p_fail: 0.005,
            l_fail_bp: 30.0,
            eta_pos: 0.5,
            eta_neg: 1.25,
            h_hold: 2.0,
            hl_a_s: 20.0,
            hl_pi_fast_s: 1800.0,
            hl_pi_slow_s: 14400.0,
            hl_off_s: 4.0 * 3600.0,
            hl_sigma_s: 1800.0,
            hl_phi_s: 1800.0,
            rho: 0.7,
            w_close: 0.5,
            clip_sigma: 4.0,
            sigma_floor_bp: 1.0,
            oracle_div_max_bp: 15.0,
            warmup_samples: 1000,
            warmup_rth_secs: 1800.0,
            sanity_bp: 300.0,
            stale_a_ms: 3000,
            stale_b_ms: 2000,
            depth_slip_bp: 10.0,
            depth_frac: 0.30,
            open_close_window_min: 2,
            weekend_opens: WeekendOpens::Off,
            off_hours_threshold_mult: 1.5,
            off_hours_size_mult: 0.5,
            min_notional_usd: 10.0,
            luld_edge_frac: 0.01,
            min_book_levels: 1,
        }
    }
}
