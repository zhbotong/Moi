import { useEffect, useMemo, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { PairLabel } from '../../components/VenueBadge';
import { Icon } from '../../icons';
import { api, errorMessage } from '../../lib/api';
import { useVenues, type VenueId } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Checkbox, Input, Segmented, Switch } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import { STATE_LABEL, pairLegA, pairLegB, type Market } from '../markets/types';
import { SESSION_KIND_LABEL, STRATEGY_KIND_LABEL, defaultSessionKind, type Pair, type RuntimeStatus, type SessionKind, type Strategy } from '../strategies/types';
import { LiveConfigForm, liveBody, liveToText, liveValid, type LiveText } from './LiveConfig';
import type { BotPreset } from './preset';
import { PaperFields, paperFromText, paperToText, type PaperText } from './PaperFields';
import { SizingFields, sizingFromText, sizingProblem, sizingToText } from './SizingFields';
import { PAIR_OVERRIDE_FIELDS, botVenues, type Bot, type BotFirstLeg, type PairOverrideKey, type PairOverrides } from './types';

/** 一个 Bot 的所有匹配对必须来自同一对交易所数据源 */
const sourceKey = (p: Pair) => `${pairLegA(p).source_id}-${pairLegB(p).source_id}`;

type OverrideText = Record<PairOverrideKey, string>;

const emptyOverrides = (): OverrideText => ({
  m_min: '',
  p_floor_bp: '',
  max_neg_entry_edge_bp: '',
  min_margin_cost_ratio: '',
  max_order_usd: '',
  max_position_usd: '',
});

function overridesToText(ov?: PairOverrides | null): OverrideText {
  const out = emptyOverrides();
  if (!ov) return out;
  for (const f of PAIR_OVERRIDE_FIELDS) {
    const v = ov[f.key];
    if (typeof v === 'number' && Number.isFinite(v)) out[f.key] = String(v);
  }
  return out;
}

function countOverrideText(t: OverrideText): number {
  return PAIR_OVERRIDE_FIELDS.filter((f) => t[f.key].trim() !== '').length;
}

function validateOverrideText(t: OverrideText): string | null {
  for (const f of PAIR_OVERRIDE_FIELDS) {
    const raw = t[f.key].trim();
    if (raw === '') continue;
    const n = Number(raw);
    if (!Number.isFinite(n)) return `${f.label} 必须是数字`;
    if (f.positiveOnly ? n <= 0 : n < 0) return `${f.label} 必须${f.positiveOnly ? '大于 0' : '不小于 0'}`;
  }
  return null;
}

function overridesFromText(t: OverrideText): PairOverrides {
  const out: PairOverrides = {};
  for (const f of PAIR_OVERRIDE_FIELDS) {
    const raw = t[f.key].trim();
    if (raw !== '') out[f.key] = Number(raw);
  }
  return out;
}

interface Picked {
  kind: SessionKind;
  enabled: boolean;
  overrides: OverrideText;
  expanded: boolean;
}

/** 新建 / 编辑 Bot（编辑只在 Bot 停止时可用）。级联流程：选策略与模式 → 选匹配对（锁定交易所组合）→ 选先打腿与账户。 */
export function BotForm({
  open,
  bot,
  preset = null,
  bots,
  strategies,
  pairs,
  markets = [],
  runtime,
  onClose,
  onSaved,
}: {
  open: boolean;
  bot: Bot | null;
  preset?: BotPreset | null;
  bots: Bot[];
  strategies: Strategy[];
  pairs: Pair[];
  markets?: Market[];
  runtime: RuntimeStatus | null;
  onClose: () => void;
  onSaved: (id: number) => Promise<void> | void;
}) {
  const { byId, venueName, venueShort, capabilities } = useVenues();
  const [name, setName] = useState('');
  const [note, setNote] = useState('');
  const [strategyId, setStrategyId] = useState('');
  const [firstLeg, setFirstLeg] = useState<BotFirstLeg>('hyperliquid');
  const [venuePairFilter, setVenuePairFilter] = useState<string>('all');
  const [picked, setPicked] = useState<Map<number, Picked>>(new Map());
  const [pickedMarkets, setPickedMarkets] = useState<Set<number>>(new Set());
  const [marketSearch, setMarketSearch] = useState('');
  const [paper, setPaper] = useState<PaperText>(paperToText());
  const [mode, setMode] = useState<'paper' | 'live'>('paper');
  const [live, setLive] = useState<LiveText>(liveToText());
  const [sizing, setSizing] = useState(sizingToText());
  const [step, setStep] = useState<0 | 1 | 2>(0);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const contentRef = useRef<HTMLDivElement>(null);

  const latest = useRef({ bot, strategies, preset });
  latest.current = { bot, strategies, preset };
  const botId = bot?.id ?? null;
  useEffect(() => {
    if (!open) return;
    const { bot: b, strategies: ss, preset: pr } = latest.current;
    setStep(0);
    setErr(null);
    setVenuePairFilter('all');
    setMarketSearch('');
    if (!b && pr) {
      setName(pr.name);
      setNote(pr.note);
      setStrategyId(String(pr.strategy_id));
      setFirstLeg('auto');
      setPicked(new Map(pr.pairs.map((p) => [p.pair_id, { kind: p.kind, enabled: true, overrides: emptyOverrides(), expanded: false }])));
      setPickedMarkets(new Set());
      setPaper(paperToText(pr.paper));
      setMode('paper');
      setLive(liveToText());
      setSizing(sizingToText());
      return;
    }
    setName(b?.name ?? '');
    setNote(b?.note ?? '');
    const initial = ss.find((s) => s.id === b?.strategy_id) ?? ss.find((s) => !s.archived);
    setStrategyId(String(initial?.id ?? ''));
    setFirstLeg(b?.first_leg ?? 'auto');
    setPicked(new Map((b?.pairs ?? []).map((p) => [p.market_pair_id, { kind: p.session_kind, enabled: p.enabled, overrides: overridesToText(p.overrides), expanded: false }])));
    setPickedMarkets(new Set((b?.targets ?? []).filter((t) => t.target_type === 'market').map((t) => t.target_id)));
    setPaper(paperToText(b?.paper));
    setMode(b?.mode ?? 'paper');
    setLive(liveToText(b?.live?.config));
    setSizing(sizingToText(b?.sizing ?? undefined));
  }, [open, botId]);

  /** 被别的运行中 Bot 占着的匹配对 → 占用者 */
  const claimed = useMemo(() => {
    const m = new Map<number, string>();
    for (const b of bots) if (b.state === 'running' && b.id !== botId) for (const p of b.pairs) if (p.enabled) m.set(p.market_pair_id, b.name);
    return m;
  }, [bots, botId]);

  const firstPicked = pairs.find((p) => picked.has(p.id));
  const lockKey = firstPicked ? sourceKey(firstPicked) : null;

  const [venueA, venueB] = useMemo<[VenueId, VenueId]>(() => {
    if (firstPicked) return [pairLegA(firstPicked).exchange, pairLegB(firstPicked).exchange];
    if (bot) return botVenues(bot);
    if (pairs[0]) return [pairLegA(pairs[0]).exchange, pairLegB(pairs[0]).exchange];
    return ['hyperliquid', 'lighter'];
  }, [firstPicked, bot, pairs]);

  const venuePairOptions = useMemo(() => {
    const seen = new Map<string, string>();
    for (const p of pairs) {
      const a = pairLegA(p);
      const b = pairLegB(p);
      const key = `${a.exchange}::${b.exchange}`;
      if (!seen.has(key)) seen.set(key, `${venueShort(a.exchange)} ↔ ${venueShort(b.exchange)}`);
    }
    return [{ value: 'all', label: '全部' }, ...Array.from(seen.entries()).map(([value, label]) => ({ value, label }))];
  }, [pairs, venueShort]);

  const visiblePairs = useMemo(
    () => (venuePairFilter === 'all' ? pairs : pairs.filter((p) => `${pairLegA(p).exchange}::${pairLegB(p).exchange}` === venuePairFilter)),
    [pairs, venuePairFilter],
  );

  const toggle = (p: Pair, on: boolean) =>
    setPicked((m) => {
      const n = new Map(m);
      if (on) n.set(p.id, { kind: defaultSessionKind(p), enabled: true, overrides: emptyOverrides(), expanded: false });
      else n.delete(p.id);
      return n;
    });
  const patchPick = (id: number, patch: Partial<Picked>) => setPicked((m) => (m.has(id) ? new Map(m).set(id, { ...m.get(id)!, ...patch }) : m));
  const patchOverride = (id: number, key: PairOverrideKey, val: string) =>
    setPicked((m) => {
      const cur = m.get(id);
      if (!cur) return m;
      return new Map(m).set(id, { ...cur, overrides: { ...cur.overrides, [key]: val } });
    });

  // 当是 legacy (hyperliquid, lighter) 时保持旧的 first_leg 枚举值以兼容旧后端
  const isLegacyPair = venueA === 'hyperliquid' && venueB === 'lighter';
  const valLegA: BotFirstLeg = isLegacyPair ? 'hyperliquid' : 'leg_a';
  const valLegB: BotFirstLeg = isLegacyPair ? 'lighter' : 'leg_b';
  const normalizedFirstLeg: BotFirstLeg =
    firstLeg === 'auto'
      ? 'auto'
      : firstLeg === 'leg_a' || firstLeg === 'hyperliquid'
        ? valLegA
        : valLegB;

  const firstLegOptions: { value: BotFirstLeg; label: string }[] = [
    { value: valLegA, label: `${venueName(venueA)} 先` },
    { value: valLegB, label: `${venueName(venueB)} 先` },
    { value: 'auto', label: '自动（动态选薄腿/慢腿）' },
  ];

  const selectedStrategy = strategies.find((s) => String(s.id) === strategyId);
  const isSingleMarket = selectedStrategy?.kind === 'directional';
  const strategyOptions = strategies
    .filter((s) => !s.archived || String(s.id) === strategyId)
    .map((s) => ({
      value: String(s.id),
      label: `${s.name}（${STRATEGY_KIND_LABEL[s.kind ?? 'spread_arb'] ?? s.kind} · v${s.version}）`,
    }));
  const sizingError = isSingleMarket ? null : sizingProblem(sizing);
  const overrideError = useMemo(() => {
    if (isSingleMarket) return null;
    for (const pk of picked.values()) {
      const e = validateOverrideText(pk.overrides);
      if (e) return e;
    }
    return null;
  }, [picked, isSingleMarket]);
  const liveAllowed = runtime?.live?.allow === true;
  const effectiveMode: 'paper' | 'live' = isSingleMarket ? 'paper' : mode;
  const liveOk = effectiveMode === 'paper' || (liveAllowed && liveValid(live, byId(venueA), byId(venueB)));
  const hasTargets = isSingleMarket ? pickedMarkets.size > 0 : picked.size > 0;
  const canSave = name.trim() !== '' && strategyId !== '' && strategies.some((s) => String(s.id) === strategyId) && hasTargets && liveOk && sizingError == null && overrideError == null;

  const visibleMarkets = useMemo(() => {
    const q = marketSearch.trim().toLowerCase();
    return markets
      .filter((m) => m.active && m.status === 'active' && (m.exchange === 'hyperliquid' || m.exchange === 'lighter'))
      .filter((m) => !q || m.symbol.toLowerCase().includes(q) || m.exchange.toLowerCase().includes(q))
      .slice(0, 80);
  }, [markets, marketSearch]);

  const submit = async () => {
    setBusy(true);
    setErr(null);
    try {
      const body = isSingleMarket
        ? {
            name,
            note,
            strategy_id: Number(strategyId),
            mode: 'paper' as const,
            targets: [...pickedMarkets].map((market_id) => ({ market_id, enabled: true })),
            paper: paperFromText(paper, [venueA, venueB], (v) => capabilities(v)?.default_latency_ms ?? 500),
          }
        : {
            name,
            note,
            strategy_id: Number(strategyId),
            first_leg: normalizedFirstLeg,
            mode,
            pairs: pairs
              .filter((p) => picked.has(p.id))
              .map((p) => {
                const pk = picked.get(p.id)!;
                const ov = overridesFromText(pk.overrides);
                return {
                  pair_id: p.id,
                  session_kind: pk.kind,
                  enabled: pk.enabled,
                  ...(Object.keys(ov).length > 0 ? { overrides: ov } : { overrides: {} }),
                };
              }),
            paper: paperFromText(paper, [venueA, venueB], (v) => capabilities(v)?.default_latency_ms ?? 500),
            sizing: sizingFromText(sizing),
          };
      const saved = bot ? await api.patch<Bot>(`/api/bots/${bot.id}`, body) : await api.post<Bot>('/api/bots', body);
      if (effectiveMode === 'live') {
        try {
          await api.put(`/api/bots/${saved.id}/live`, liveBody(live, venueA, venueB, { leverage: sizing.leverage, setLeverage: true }));
        } catch (e) {
          toast.error({ title: `「${saved.name}」已保存，但实盘配置没存上`, description: errorMessage(e) });
          await onSaved(saved.id);
          onClose();
          return;
        }
      }
      toast.success(bot ? `已保存「${saved.name}」` : `已创建「${saved.name}」：还没有启动`);
      await onSaved(saved.id);
      onClose();
    } catch (e) {
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const kinds = (Object.keys(SESSION_KIND_LABEL) as SessionKind[]).map((k) => ({ value: k, label: SESSION_KIND_LABEL[k] }));
  const step1Ok = name.trim() !== '' && strategyId !== '' && strategies.some((s) => String(s.id) === strategyId) && (effectiveMode === 'paper' || liveAllowed);
  const step2Ok = hasTargets && overrideError == null;
  const canGoTo = (target: 0 | 1 | 2) => target === 0 || (target === 1 && step1Ok) || (target === 2 && step1Ok && step2Ok);

  const goTo = (target: 0 | 1 | 2) => {
    if (!canGoTo(target)) return;
    setStep(target);
    requestAnimationFrame(() => {
      contentRef.current?.closest('.modal-bd')?.scrollTo({ top: 0 });
    });
  };

  const steps: { id: 0 | 1 | 2; title: string; sub: string }[] = [
    { id: 0, title: '基础与策略', sub: '名称、模板与模式' },
    { id: 1, title: isSingleMarket ? '单市场标的' : '匹配对', sub: isSingleMarket ? `已选 ${pickedMarkets.size} 个市场` : `已选 ${picked.size} 个匹配对` },
    { id: 2, title: '执行与资金', sub: effectiveMode === 'live' ? '腿顺序、仓位与实盘账户' : isSingleMarket ? '模拟撮合参数' : '腿顺序、仓位与模拟参数' },
  ];

  const stepHint =
    step === 0
      ? !name.trim()
        ? '请先填写 Bot 名称'
        : !strategyId || !strategies.some((s) => String(s.id) === strategyId)
          ? '请选择策略模板'
          : effectiveMode === 'live' && !liveAllowed
            ? '实盘总闸未开启'
            : null
      : step === 1
        ? !hasTargets
          ? isSingleMarket
            ? '请至少选择一个市场'
            : '请至少选择一个匹配对'
          : overrideError
        : sizingError ?? (!liveOk ? '请完善实盘账户与风控配置' : null);

  const initialMarketCount = (bot?.targets ?? []).filter((t) => t.target_type === 'market').length;
  const dirty =
    open &&
    !busy &&
    (name !== (bot?.name ?? '') ||
      note !== (bot?.note ?? '') ||
      picked.size !== (bot?.pairs.length ?? 0) ||
      pickedMarkets.size !== initialMarketCount ||
      JSON.stringify(sizing) !== JSON.stringify(sizingToText(bot?.sizing ?? undefined)));

  return (
    <Modal
      open={open}
      onClose={() => !busy && onClose()}
      dirty={dirty}
      width={720}
      className="bf-modal"
      title={bot ? `编辑「${bot.name}」` : '新建 Bot'}
      description="按步骤完成基础配置、交易标的与执行参数。纸面模式本地模拟撮合，实盘模式需开启总闸并经过预检确认。"
      footer={
        <div className="bf-footer">
          <div className="bf-footer-left">
            <Button variant="ghost" onClick={onClose} disabled={busy}>
              取消
            </Button>
            {stepHint && <span className="bf-ft-hint">{stepHint}</span>}
          </div>
          <div className="bf-footer-right">
            {step > 0 && (
              <Button variant="ghost" icon="chevronLeft" onClick={() => goTo((step - 1) as 0 | 1 | 2)} disabled={busy}>
                上一步
              </Button>
            )}
            {step < 2 ? (
              <Button variant="primary" iconRight="chevronRight" disabled={!canGoTo((step + 1) as 1 | 2)} onClick={() => goTo((step + 1) as 1 | 2)}>
                下一步
              </Button>
            ) : (
              <Button variant="primary" icon={bot ? 'check' : 'plus'} loading={busy} disabled={!canSave} onClick={() => void submit()}>
                {bot ? '保存' : '创建'}
              </Button>
            )}
          </div>
        </div>
      }
    >
      <div className="bf" ref={contentRef}>
        <nav className="bf-stepper" aria-label="创建步骤">
          {steps.map((s) => {
            const active = step === s.id;
            const done = (s.id === 0 && step > 0 && step1Ok) || (s.id === 1 && step > 1 && step2Ok);
            const reachable = canGoTo(s.id);
            return (
              <button
                key={s.id}
                type="button"
                className={`bf-step${active ? ' is-active' : ''}${done ? ' is-done' : ''}`}
                disabled={!reachable}
                aria-current={active ? 'step' : undefined}
                onClick={() => goTo(s.id)}
              >
                <span className="bf-step-num">{done ? <Icon name="check" size={12} /> : s.id + 1}</span>
                <span className="bf-step-txt">
                  <span className="bf-step-title">{s.title}</span>
                  <span className="bf-step-sub">{s.sub}</span>
                </span>
              </button>
            );
          })}
        </nav>

        {step === 0 && (
          <>
            {!bot && preset && (
              <div className="callout callout-info">
                按<b>回测 #{preset.fromBacktest}</b> 的设置预填（模板、匹配对和纸面交易所参数），一律纸面。
                {(() => {
                  const cur = strategies.find((s) => s.id === Number(strategyId));
                  return cur && cur.version !== preset.version ? <b>　注意：回测跑的是模板 v{preset.version}，这个模板现在是 v{cur.version}，Bot 会按 v{cur.version} 的参数跑。</b> : null;
                })()}
              </div>
            )}
            <div className="bf-grid">
              <Field label="名称" required>
                <Input aria-label="名称" value={name} onChange={setName} placeholder="例如：美股纸面 1" />
              </Field>
              <Field label="策略模板" required hint="Bot 用这个模板的参数；模板里热更新的参数改了会自动推给运行中的 Bot">
                {strategies.filter((s) => !s.archived).length === 0 ? (
                  <div className="callout callout-warn">
                    还没有可用的策略模板。<Link to="/strategies">去策略管理新建一个</Link>
                  </div>
                ) : (
                  <Select<string> aria-label="策略模板" value={strategyId} onChange={setStrategyId} options={strategyOptions} />
                )}
              </Field>
            </div>
            {!isSingleMarket ? (
              <>
                <Field label="运行方式" hint={mode === 'live' ? '实盘会用保险库里的私钥向两个交易所下真单。实盘路径请先小额验证。' : '纸面：不读任何密钥、不下任何真单'}>
                  <Segmented<'paper' | 'live'>
                    aria-label="运行方式"
                    value={mode}
                    onChange={setMode}
                    options={[
                      { value: 'paper', label: '纸面' },
                      { value: 'live', label: '实盘', icon: 'siren' },
                    ]}
                  />
                </Field>
                {mode === 'live' && !liveAllowed && (
                  <div className="callout callout-bad">
                    实盘没有开放：配置文件 <code>[strategy]</code> 里的 <code>allow_live</code> 是 <code>false</code>（默认）。这个总闸只能改配置文件并重启 moid，界面和 API 都改不了。
                  </div>
                )}
              </>
            ) : (
              <div className="callout callout-info">
                单所方向性策略当前仅支持<b>纸面</b>运行；单笔名义额与杠杆/敞口上限在所选策略模板的「方向信号 / 策略风控」中配置。
              </div>
            )}
            <Field label="备注（可选）">
              <Input aria-label="备注" value={note} onChange={setNote} placeholder="例如用途、资金规模、测试目的" />
            </Field>
          </>
        )}

        {step === 1 &&
          (isSingleMarket ? (
            <div className="bf-sec">
              <div className="bf-sec-hd">
                <b>单市场标的</b>
                <span className="muted">已选 {pickedMarkets.size} 个。从「市场目录」中同步的活跃永续市场里选择。</span>
              </div>
              <Input aria-label="搜索市场" value={marketSearch} onChange={setMarketSearch} placeholder="按品种或交易所筛选（例如 BTC、NVDA、hyperliquid）" />
              {visibleMarkets.length === 0 ? (
                <div className="callout callout-warn">
                  没有匹配的可交易市场。<Link to="/markets">去市场目录同步数据源</Link>。
                </div>
              ) : (
                <ul className="wm bf-pairs">
                  {visibleMarkets.map((m) => {
                    const on = pickedMarkets.has(m.id);
                    return (
                      <li key={m.id} className={`bf-pair-item${on ? ' is-on' : ''}`}>
                        <div className="bf-pair-row">
                          <label className="wm-pick">
                            <Checkbox
                              aria-label={`选择 ${m.symbol}`}
                              checked={on}
                              onChange={(v) =>
                                setPickedMarkets((prev) => {
                                  const next = new Set(prev);
                                  if (v) next.add(m.id);
                                  else next.delete(m.id);
                                  return next;
                                })
                              }
                            />
                            <span className="wm-name">
                              <span className="mk-name">
                                {m.symbol}
                                <Badge tone="neutral">{venueShort(m.exchange)}</Badge>
                                {m.dex && <Badge tone="neutral">{m.dex}</Badge>}
                              </span>
                              <span className="mk-sub muted">
                                {m.source_label} · 步长 10⁻{m.size_decimals}
                              </span>
                            </span>
                          </label>
                        </div>
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          ) : (
            <div className="bf-sec">
              <div className="bf-sec-hd">
                <b>匹配对</b>
                <span className="muted">
                  已选 {picked.size} 个。同一个匹配对同一时间只能属于一个运行中的 Bot；一个 Bot 的匹配对必须来自同一对交易所数据源（当前锁定：{venueShort(venueA)} ↔ {venueShort(venueB)}）。
                </span>
              </div>
              {venuePairOptions.length > 2 && (
                <Segmented<string> size="sm" aria-label="按交易所组合筛选" value={venuePairFilter} onChange={setVenuePairFilter} options={venuePairOptions} />
              )}
              {pairs.length === 0 ? (
                <div className="callout callout-warn">
                  还没有匹配对。<Link to="/markets">先去市场目录确认匹配</Link>——这里不会按名字去猜。
                </div>
              ) : (
                <ul className="wm bf-pairs">
                  {visiblePairs.map((p) => {
                    const legA = pairLegA(p);
                    const legB = pairLegB(p);
                    const on = picked.has(p.id);
                    const owner = claimed.get(p.id);
                    const otherSource = lockKey != null && !on && sourceKey(p) !== lockKey;
                    const reason = owner ? `「${owner}」运行中占用` : otherSource ? '数据源和已选的不同' : null;
                    const pk = picked.get(p.id);
                    const ovCount = pk ? countOverrideText(pk.overrides) : 0;
                    const ovErr = pk ? validateOverrideText(pk.overrides) : null;
                    return (
                      <li key={p.id} className={`bf-pair-item${on ? ' is-on' : ''}${reason ? ' is-off' : ''}`}>
                        <div className="bf-pair-row">
                          <label className="wm-pick">
                            <Checkbox aria-label={`选择 ${p.symbol}`} checked={on} disabled={reason != null} onChange={(v) => toggle(p, v)} />
                            <span className="wm-name">
                              <span className="mk-name">
                                {p.symbol}
                                {p.state !== 'active' && <Badge tone="warn">{STATE_LABEL[p.state]}</Badge>}
                                {reason && <Badge tone="neutral">{reason}</Badge>}
                              </span>
                              <span className="mk-sub muted">
                                <PairLabel legA={{ venue: legA.exchange, symbol: legA.symbol }} legB={{ venue: legB.exchange, symbol: legB.symbol }} compact />
                              </span>
                            </span>
                          </label>
                          {on && pk && (
                            <div className="bf-pick-ctl">
                              <Select<SessionKind> size="sm" aria-label={`${p.symbol} 的时段规则`} value={pk.kind} onChange={(v) => patchPick(p.id, { kind: v })} options={kinds} />
                              <span className="bf-open">
                                <Switch aria-label={`${p.symbol} 开仓`} checked={pk.enabled} onChange={(v) => patchPick(p.id, { enabled: v })} />
                                <span className="muted">{pk.enabled ? '开仓' : '只看信号'}</span>
                              </span>
                              <Button
                                size="sm"
                                variant={ovCount > 0 ? 'secondary' : 'ghost'}
                                aria-expanded={pk.expanded}
                                onClick={() => patchPick(p.id, { expanded: !pk.expanded })}
                              >
                                参数覆写{ovCount > 0 ? ` (${ovCount})` : ''}
                              </Button>
                            </div>
                          )}
                        </div>
                        {on && pk?.expanded && (
                          <div className="bf-ovr">
                            <div className="bf-ovr-hd">
                              <span className="muted">留空继承策略模板 / Bot 默认值</span>
                              {ovCount > 0 && (
                                <Button size="sm" variant="ghost" onClick={() => patchPick(p.id, { overrides: emptyOverrides() })}>
                                  清空覆写
                                </Button>
                              )}
                            </div>
                            <div className="bf-ovr-grid">
                              {PAIR_OVERRIDE_FIELDS.map((f) => (
                                <label key={f.key} className="bf-ovr-field">
                                  <span>{f.label}</span>
                                  <Input
                                    mono
                                    size="sm"
                                    aria-label={`${p.symbol} ${f.label}`}
                                    value={pk.overrides[f.key]}
                                    onChange={(v) => patchOverride(p.id, f.key, v)}
                                    placeholder="默认"
                                  />
                                </label>
                              ))}
                            </div>
                            {ovErr && (
                              <p className="form-err" role="alert">
                                {ovErr}
                              </p>
                            )}
                          </div>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          ))}

        {step === 2 && (
          <>
            <div className="bf-summary">
              <span>
                <b>{name.trim()}</b>
              </span>
              <Badge tone="neutral">{selectedStrategy?.name ?? '—'}</Badge>
              <Badge tone={effectiveMode === 'live' ? 'warn' : 'info'}>{effectiveMode === 'live' ? '实盘' : '纸面'}</Badge>
              <Badge tone="neutral">{isSingleMarket ? `${pickedMarkets.size} 个市场` : `${picked.size} 个匹配对 · ${venueShort(venueA)} ↔ ${venueShort(venueB)}`}</Badge>
            </div>

            {!isSingleMarket && (
              <>
                <Field label="先打哪一腿" hint="自动模式会按当前方向的两所盘口深度、往返延迟与点差动态优先打更薄或更慢的一侧">
                  <Segmented<BotFirstLeg> aria-label="先打哪一腿" value={normalizedFirstLeg} onChange={setFirstLeg} options={firstLegOptions} />
                </Field>
                <SizingFields value={sizing} onChange={setSizing} />
                {bot && !bot.sizing && <p className="muted">此 Bot 尚未保存独立仓位配置；请确认上面的金额后保存。</p>}
              </>
            )}

            {effectiveMode === 'live' ? (
              <LiveConfigForm value={live} onChange={setLive} venueA={venueA} venueB={venueB} sizingManaged />
            ) : (
              <PaperFields value={paper} onChange={setPaper} venues={[venueA, venueB]} />
            )}
            {err && (
              <p className="form-err" role="alert">
                {err}
              </p>
            )}
          </>
        )}
      </div>
    </Modal>
  );
}
