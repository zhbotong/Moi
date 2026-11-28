import { useEffect, useMemo, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { PairLabel } from '../../components/VenueBadge';
import { api, errorMessage } from '../../lib/api';
import { useVenues, type VenueId } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Drawer } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Checkbox, Input, Segmented, Switch } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import { STATE_LABEL, marketScope, pairLegA, pairLegB } from '../markets/types';
import { SESSION_KIND_LABEL, type Pair, type RuntimeStatus, type SessionKind, type Strategy } from '../strategies/types';
import { LiveConfigForm, liveBody, liveToText, liveValid, type LiveText } from './LiveConfig';
import type { BotPreset } from './preset';
import { PaperFields, paperFromText, paperToText, type PaperText } from './PaperFields';
import { SizingFields, sizingFromText, sizingProblem, sizingToText } from './SizingFields';
import { botVenues, type Bot, type BotFirstLeg } from './types';

function defaultKind(p: Pair): SessionKind {
  const legA = pairLegA(p);
  const extraKind = legA.extra?.default_session_kind;
  if (extraKind === 'nyse' || extraKind === '24x7') return extraKind;
  return marketScope(legA) === '' ? '24x7' : 'nyse';
}

/** 一个 Bot 的所有匹配对必须来自同一对交易所数据源 */
const sourceKey = (p: Pair) => `${pairLegA(p).source_id}-${pairLegB(p).source_id}`;

interface Picked {
  kind: SessionKind;
  enabled: boolean;
}

/** 新建 / 编辑 Bot（编辑只在 Bot 停止时可用）。级联流程：选策略与模式 → 选匹配对（锁定交易所组合）→ 选先打腿与账户。 */
export function BotForm({
  open,
  bot,
  preset = null,
  bots,
  strategies,
  pairs,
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
  const [paper, setPaper] = useState<PaperText>(paperToText());
  const [mode, setMode] = useState<'paper' | 'live'>('paper');
  const [live, setLive] = useState<LiveText>(liveToText());
  const [sizing, setSizing] = useState(sizingToText());
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  const latest = useRef({ bot, strategies, preset });
  latest.current = { bot, strategies, preset };
  const botId = bot?.id ?? null;
  useEffect(() => {
    if (!open) return;
    const { bot: b, strategies: ss, preset: pr } = latest.current;
    setErr(null);
    setVenuePairFilter('all');
    if (!b && pr) {
      setName(pr.name);
      setNote(pr.note);
      setStrategyId(String(pr.strategy_id));
      setFirstLeg('auto');
      setPicked(new Map(pr.pairs.map((p) => [p.pair_id, { kind: p.kind, enabled: true }])));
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
    setPicked(new Map((b?.pairs ?? []).map((p) => [p.market_pair_id, { kind: p.session_kind, enabled: p.enabled }])));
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
      if (on) n.set(p.id, { kind: defaultKind(p), enabled: true });
      else n.delete(p.id);
      return n;
    });
  const patchPick = (id: number, patch: Partial<Picked>) => setPicked((m) => (m.has(id) ? new Map(m).set(id, { ...m.get(id)!, ...patch }) : m));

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

  const strategyOptions = strategies
    .filter((s) => !s.archived || String(s.id) === strategyId)
    .map((s) => ({ value: String(s.id), label: `${s.name}（v${s.version}）` }));
  const sizingError = sizingProblem(sizing);
  const liveAllowed = runtime?.live?.allow === true;
  const liveOk = mode === 'paper' || (liveAllowed && liveValid(live, byId(venueA), byId(venueB)));
  const canSave = name.trim() !== '' && strategyId !== '' && strategies.some((s) => String(s.id) === strategyId) && picked.size > 0 && liveOk && sizingError == null;

  const submit = async () => {
    setBusy(true);
    setErr(null);
    try {
      const body = {
        name,
        note,
        strategy_id: Number(strategyId),
        first_leg: normalizedFirstLeg,
        mode,
        pairs: pairs.filter((p) => picked.has(p.id)).map((p) => ({ pair_id: p.id, session_kind: picked.get(p.id)!.kind, enabled: picked.get(p.id)!.enabled })),
        paper: paperFromText(paper, [venueA, venueB], (v) => capabilities(v)?.default_latency_ms ?? 500),
        sizing: sizingFromText(sizing),
      };
      const saved = bot ? await api.patch<Bot>(`/api/bots/${bot.id}`, body) : await api.post<Bot>('/api/bots', body);
      if (mode === 'live') {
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
  return (
    <Drawer
      open={open}
      onClose={() => !busy && onClose()}
      dirty={open && !busy && (name !== (bot?.name ?? '') || note !== (bot?.note ?? '') || picked.size !== (bot?.pairs.length ?? 0) || JSON.stringify(sizing) !== JSON.stringify(sizingToText(bot?.sizing ?? undefined)))}
      width={660}
      title={bot ? `编辑「${bot.name}」` : '新建 Bot'}
      description="Bot = 一个策略模板 + 一批已确认的匹配对。纸面：吃两边的真实行情，成交由本地的模拟交易所按保守模型撮合，不读任何密钥、不下任何真单。实盘要先在配置文件里打开总闸，并且要经过预检和确认。"
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" icon={bot ? 'check' : 'plus'} loading={busy} disabled={!canSave} onClick={() => void submit()}>
            {bot ? '保存' : '创建'}
          </Button>
        </>
      }
    >
      <div className="bf">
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
        <div className="bf-grid">
          <Field label="先打哪一腿" hint="自动模式会按当前方向的两所盘口深度、往返延迟与点差动态优先打更薄或更慢的一侧">
            <Segmented<BotFirstLeg> aria-label="先打哪一腿" value={normalizedFirstLeg} onChange={setFirstLeg} options={firstLegOptions} />
          </Field>
        </div>
        <SizingFields value={sizing} onChange={setSizing} />
        {bot && !bot.sizing && <p className="muted">此 Bot 尚未保存独立仓位配置；请确认上面的金额后保存。</p>}
        <Field label="备注（可选）">
          <Input aria-label="备注" value={note} onChange={setNote} />
        </Field>

        <div className="bf-sec">
          <div className="bf-sec-hd">
            <b>匹配对</b>
            <span className="muted">已选 {picked.size} 个。同一个匹配对同一时间只能属于一个运行中的 Bot；一个 Bot 的匹配对必须来自同一对交易所数据源（当前锁定：{venueShort(venueA)} ↔ {venueShort(venueB)}）。</span>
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
                return (
                  <li key={p.id} className={`${on ? 'is-on' : ''}${reason ? ' is-off' : ''}`}>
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
                      </div>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </div>

        {mode === 'live' ? (
          <LiveConfigForm value={live} onChange={setLive} venueA={venueA} venueB={venueB} sizingManaged />
        ) : (
          <PaperFields value={paper} onChange={setPaper} venues={[venueA, venueB]} />
        )}
        {err && (
          <p className="form-err" role="alert">
            {err}
          </p>
        )}
      </div>
    </Drawer>
  );
}
