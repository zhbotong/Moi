/**
 * 术语表：界面里用到、但不是人人天天在用的词，一处写清楚。
 * 用 `<Term k="bp">bp</Term>`（`ui/Term.tsx`）把词标成虚下划线，悬停或键盘聚焦就出解释——
 * 以前这些词要么没解释，要么每个页面各写一句、写得还不一样。
 */
export interface TermDef {
  /** 全称 / 正式叫法 */
  name: string;
  /** 一两句话的解释 */
  text: string;
}

export const GLOSSARY = {
  bp: { name: 'bp（基点）', text: '万分之一。1bp = 0.01%。价差 +12.3bp 就是两边的价格差了约 0.123%。成本、阈值、止损都用 bp 表示。' },
  lot: { name: 'lot（持仓单元）', text: '一次开仓形成的一份持仓：带着自己的方向、入场边际、止损线和盈亏。同一个匹配对可以有好几层 lot；平仓也是按 lot 平。' },
  layer: { name: '层', text: '价差越大开得越多：每一层有自己的开仓阈值，价差到了那一层才开那一层的 lot。' },
  guard: { name: '对冲守护', text: '两条腿没能一起成交、净敞口超过零头并持续一段时间后，守护会自动补腿或回滚，把敞口压回去。补腿反复失败就冻结并发 P0 告警，交给人处理。' },
  freeze: { name: '冻结', text: '某个品种两边的真实持仓和 lot 长时间对不上、守护又处理不了：这个品种不再下任何单，等你核对两边持仓后手动解冻。' },
  luld: { name: 'LULD（涨跌停熔断带）', text: '美股的单股熔断价格带。非正常交易时段，价格贴近熔断带边缘时不在那个方向开仓。24x7 的币种没有这个。' },
  growth: { name: 'growth（HIP-3 growth 模式）', text: 'Hyperliquid 上 HIP-3 builder dex 的一种费率模式，手续费比非 growth 的市场低。' },
  reduceOnly: { name: 'reduce-only（只减仓）', text: '只允许让持仓变小的单，不能开新仓、不能加仓。Kill L2 起所有下单都是 reduce-only。' },
  hot: { name: '热更新', text: '参数改了立刻推给正在运行的监控和 Bot，不用重启。标「需重启」的参数只存进模板，下次启动才生效。' },
  e1: { name: 'E1（吃单对冲）', text: '两边都用吃单（taker）成交：快、成本高。实盘目前只允许 E1。' },
  e3: { name: 'E3（HL 挂单）', text: '在 Hyperliquid 挂单等成交、成交后再在 Lighter 吃单对冲：成本低但依赖私有流和撤单，目前只能纸面和回测。' },
  p0: { name: 'P0 告警', text: '最严重：敞口可能没对冲、引擎崩了、熔断、启动对账发现来历不明的持仓。要立刻看。' },
  p1: { name: 'P1 告警', text: '需要尽快看：自动暂停、保证金使用率高、持仓轮询连续失败、对账平账等。' },
  warmup: { name: '预热', text: '估计器要先攒够样本才能算出价差的中枢 μ 和波动 σ；没攒够之前不出信号、不开仓。重启后估计器 72 小时内可以恢复，不用重新预热。' },
  probation: { name: '试用期', text: '新的实盘 Bot 在完成规定个数的实盘来回（或运行满规定小时数）之前，层数钳到 1、单笔名义额钳到小额。' },
  edge: { name: '边际（M）与阈值（E₀）', text: '边际 M = 现在可执行的价差 − 中枢 μ（已经扣掉成本前的“多出来的那部分”）。M 超过某一层的阈值 E_k，才开那一层。E₀ 是第一层的阈值。信号表里 + = 卖 HL 买 Lighter，− = 买 HL 卖 Lighter；M ≥ E₀ 时变绿。' },
  mu: { name: '中枢 μ', text: '两边价差的在线估计均值：价差围着它上下摆。开仓看的是价差偏离它多远。' },
  sigma: { name: '波动 σ', text: '价差波动的在线估计。止损线 = max(下限, 倍数 × σ)，行情越躁止损线越宽。' },
  kill: { name: 'Kill', text: '全局紧急开关，四级：L1 禁止开仓、L2 只减仓、L3 全部平仓、L4 全撤停机。对所有运行中的 Bot 立刻生效，落库，重启后保持。' },
  dex: { name: 'dex（Hyperliquid 的永续交易所）', text: 'Hyperliquid 有一个主 dex 和若干 HIP-3 builder dex（如 io、xyz）。美股永续在 HIP-3 dex 里，币种在主 dex 里。' },
  nyse: { name: 'nyse / 24x7（时段类型）', text: 'nyse：按美股时段运行（有盘前盘后、休市日、LULD）；24x7：没有时段和休市，主 dex 币种的默认。24x7 的行为没有验证过。' },
} satisfies Record<string, TermDef>;

export type TermKey = keyof typeof GLOSSARY;
