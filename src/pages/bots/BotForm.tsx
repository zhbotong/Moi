import { useEffect, useMemo, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { api, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Drawer } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Checkbox, Input, Segmented, Switch } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import { STATE_LABEL } from '../markets/types';
import { SESSION_KIND_LABEL, STRATEGY_KIND_LABEL, type Pair, type RuntimeStatus, type SessionKind, type Strategy, type StrategyKind } from '../strategies/types';
import { HedgeFields, hedgeFromText, hedgeProblem, hedgeToText, type HedgeText } from './HedgeFields';
import { LiveConfigForm, liveBody, liveToText, liveValid, type LiveText } from './LiveConfig';
import type { BotPreset } from './preset';
import { PaperFields, paperFromText, paperToText, type PaperText } from './PaperFields';
import { SizingFields, sizingFromText, sizingProblem, sizingToText } from './SizingFields';
import { FIRST_LEG_LABEL, type Bot, type BotFirstLeg } from './types';

const defaultKind = (p: Pair): SessionKind => (p.hl.dex === '' ? '24x7' : 'nyse');
/** 一个 Bot 的所有匹配对必须来自同一个 HL 数据源和同一个 Lighter 数据源 */
const sourceKey = (p: Pair) => `${p.hl.source_id}-${p.lt.source_id}`;

interface Picked {
  kind: SessionKind;
  enabled: boolean;
}


/** 新建 / 编辑 Bot（编辑只在 Bot 停止时可用）。默认纸面：吃真实行情、模拟交易所撮合、不下真单；实盘要配置文件里打开总闸。 */
export function BotForm({ open, bot, preset = null, bots, strategies, pairs, runtime, onClose, onSaved }: { open: boolean; bot: Bot | null; /** 新建时的初始值（例如从回测报告带过来） */ preset?: BotPreset | null; bots: Bot[]; strategies: Strategy[]; pairs: Pair[]; runtime: RuntimeStatus | null; onClose: () => void; onSaved: (id: number) => Promise<void> | void }) {
  const [name, setName] = useState('');
  const [note, setNote] = useState('');
  const [strategyId, setStrategyId] = useState('');
  const [selectedKind, setSelectedKind] = useState<StrategyKind>('spread');
  const [firstLeg, setFirstLeg] = useState<BotFirstLeg>('hyperliquid');
  const [picked, setPicked] = useState<Map<number, Picked>>(new Map());
  const [paper, setPaper] = useState<PaperText>(paperToText());
  const [mode, setMode] = useState<'paper' | 'live'>('paper');
  const [live, setLive] = useState<LiveText>(liveToText());
  const [sizing, setSizing] = useState(sizingToText());
  const [hedge, setHedge] = useState<HedgeText>(hedgeToText());
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  // 页面每几秒刷新一次 Bot 列表（新对象）：表单只能在“打开 / 换了目标”时初始化，不能被刷新重置
  const latest = useRef({ bot, strategies, preset });
  latest.current = { bot, strategies, preset };
  const botId = bot?.id ?? null;
  useEffect(() => {
    if (!open) return;
    const { bot: b, strategies: ss, preset: pr } = latest.current;
    setErr(null);
    if (!b && pr) {
      // 从回测带过来：模板、匹配对和纸面交易所参数照回测的来；一律纸面
      setName(pr.name);
      setNote(pr.note);
      setStrategyId(String(pr.strategy_id));
      setSelectedKind(ss.find((s) => s.id === pr.strategy_id)?.kind ?? 'spread');
      setFirstLeg('hyperliquid');
      setPicked(new Map(pr.pairs.map((p) => [p.pair_id, { kind: p.kind, enabled: true }])));
      setPaper(paperToText(pr.paper));
      setMode('paper');
      setLive(liveToText());
      setHedge(hedgeToText(pr.hedge ?? undefined));
      setSizing(sizingToText(pr.hedge ? { leverage: pr.hedge.leverage, max_order_usd: Math.min(500, pr.hedge.max_leg_usd), max_position_usd: pr.hedge.max_leg_usd } : undefined));
      return;
    }
    setName(b?.name ?? '');
    setNote(b?.note ?? '');
    const initial = ss.find((s) => s.id === b?.strategy_id) ?? ss.find((s) => !s.archived);
    setStrategyId(String(initial?.id ?? ''));
    setSelectedKind(b?.kind ?? initial?.kind ?? 'spread');
    setFirstLeg(b?.first_leg ?? 'hyperliquid');
    setPicked(new Map((b?.pairs ?? []).map((p) => [p.market_pair_id, { kind: p.session_kind, enabled: p.enabled }])));
    setPaper(paperToText(b?.paper));
    setMode(b?.mode ?? 'paper');
    setLive(liveToText(b?.live?.config));
    setHedge(hedgeToText(b?.hedge ?? undefined));
    setSizing(sizingToText(b?.sizing ?? (b?.hedge ? { leverage: b.hedge.leverage, max_order_usd: Math.min(500, b.hedge.max_leg_usd), max_position_usd: b.hedge.max_leg_usd } : undefined)));
  }, [open, botId]);

  /** 被别的运行中 Bot 占着的匹配对 → 占用者 */
  const claimed = useMemo(() => {
    const m = new Map<number, string>();
    for (const b of bots) if (b.state === 'running' && b.id !== botId) for (const p of b.pairs) if (p.enabled) m.set(p.market_pair_id, b.name);
    return m;
  }, [bots, botId]);

  const firstPicked = pairs.find((p) => picked.has(p.id));
  const lockKey = firstPicked ? sourceKey(firstPicked) : null;

  const toggle = (p: Pair, on: boolean) =>
    setPicked((m) => {
      const n = new Map(m);
      if (on) n.set(p.id, { kind: defaultKind(p), enabled: true });
      else n.delete(p.id);
      return n;
    });
  const patchPick = (id: number, patch: Partial<Picked>) => setPicked((m) => (m.has(id) ? new Map(m).set(id, { ...m.get(id)!, ...patch }) : m));

  // 策略类型跟着模板走：跨所对冲的 Bot 只能用对冲模板，价差套利的只能用价差模板（编辑时不能换类型）
  const kindOf = (s: Strategy | undefined) => s?.kind ?? 'spread';
  const editKind = bot ? (bot.kind ?? 'spread') : null;
  const strategyOptions = strategies
    .filter((s) => !s.archived || String(s.id) === strategyId)
    .filter((s) => editKind == null || kindOf(s) === editKind)
    .filter((s) => kindOf(s) === selectedKind)
    .map((s) => ({ value: String(s.id), label: `${s.name}（v${s.version}）· ${STRATEGY_KIND_LABEL[kindOf(s)]}` }));
  const hedgeValue = { ...hedge, leverage: sizing.leverage, max_leg_usd: sizing.max_position_usd };
  const sizingError = sizingProblem(sizing);
  const isHedge = selectedKind === 'hedge';
  const liveAllowed = runtime?.live?.allow === true;
  const liveOk = mode === 'paper' || (liveAllowed && liveValid(live));
  const canSave = name.trim() !== '' && strategyId !== '' && strategies.some((s) => String(s.id) === strategyId && kindOf(s) === selectedKind) && picked.size > 0 && liveOk && sizingError == null && (!isHedge || hedgeProblem(hedgeValue) == null);

  const submit = async () => {
    setBusy(true);
    setErr(null);
    try {
      const body = {
        name,
        note,
        strategy_id: Number(strategyId),
        first_leg: firstLeg,
        mode,
        pairs: pairs.filter((p) => picked.has(p.id)).map((p) => ({ pair_id: p.id, session_kind: isHedge ? '24x7' : picked.get(p.id)!.kind, enabled: picked.get(p.id)!.enabled })),
        paper: paperFromText(paper),
        sizing: sizingFromText(sizing),
        ...(isHedge ? { hedge: hedgeFromText(hedgeValue) } : {}),
      };
      const saved = bot ? await api.patch<Bot>(`/api/bots/${bot.id}`, body) : await api.post<Bot>('/api/bots', body);
      if (mode === 'live') {
        try {
          await api.put(`/api/bots/${saved.id}/live`, liveBody({ ...live, leverage: sizing.leverage, setLeverage: true }));
        } catch (e) {
          // Bot 已经存下来了，只是实盘配置没存上：不要让用户再点一次“创建”（会重名），关掉表单、提示去详情里重试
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
          {!bot && <Field label="策略类型" required><Segmented<StrategyKind> aria-label="策略类型" value={selectedKind} onChange={(k) => { setSelectedKind(k); setStrategyId(String(strategies.find((s) => !s.archived && kindOf(s) === k)?.id ?? '')); setMode('paper'); }} options={(Object.keys(STRATEGY_KIND_LABEL) as StrategyKind[]).map((value) => ({ value, label: STRATEGY_KIND_LABEL[value] }))} /></Field>}
          <Field label="名称" required>
            <Input aria-label="名称" value={name} onChange={setName} placeholder="例如：美股纸面 1" />
          </Field>
          <Field label="策略模板" required hint={isHedge ? '跨所对冲模板：开平仓按轮次走（见下面的对冲配置），模板里管手续费、分批节奏和爆仓保护的细节' : 'Bot 用这个模板的参数；模板里热更新的参数改了会自动推给运行中的 Bot'}>
            {strategies.filter((s) => !s.archived).length === 0 ? (
              <div className="callout callout-warn">
                还没有可用的策略模板。<Link to="/strategies">去策略管理新建一个</Link>
              </div>
            ) : (
              <Select<string>
                aria-label="策略模板"
                value={strategyId}
                onChange={setStrategyId}
                options={strategyOptions}
              />
            )}
          </Field>
        </div>
        <Field
          label="运行方式"
          hint={mode === 'live' ? '实盘会用保险库里的私钥向两个交易所下真单。实盘路径从未在真实交易所上跑过。' : '纸面：不读任何密钥、不下任何真单'}
        >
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
            <Segmented<BotFirstLeg> aria-label="先打哪一腿" value={firstLeg} onChange={setFirstLeg} options={(Object.keys(FIRST_LEG_LABEL) as BotFirstLeg[]).map((a) => ({ value: a, label: FIRST_LEG_LABEL[a] }))} />
          </Field>
        </div>
        <SizingFields value={sizing} onChange={setSizing} />
        {bot && !bot.sizing && <p className="muted">此 Bot 尚未保存独立仓位配置；请确认上面的金额后保存。</p>}
        <Field label="备注（可选）">
          <Input aria-label="备注" value={note} onChange={setNote} />
        </Field>

        <div className="bf-sec">
          <div className="bf-sec-hd">
            <b>{isHedge ? '标的（可多选，每轮拿一个）' : '匹配对'}</b>
            <span className="muted">已选 {picked.size} 个。同一个匹配对同一时间只能属于一个运行中的 Bot；一个 Bot 的匹配对必须来自同一个 Hyperliquid 数据源和同一个 Lighter 数据源。{isHedge && picked.size === 1 ? '只选一个时每轮都用它。' : ''}</span>
          </div>
          {pairs.length === 0 ? (
            <div className="callout callout-warn">
              还没有匹配对。<Link to="/markets">先去市场目录确认匹配</Link>——这里不会按名字去猜。
            </div>
          ) : (
            <ul className="wm bf-pairs">
              {pairs.map((p) => {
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
                          {p.hl.symbol} ↔ {p.lt.symbol}
                        </span>
                      </span>
                    </label>
                    {on && pk && (
                      <div className="bf-pick-ctl">
                        {isHedge ? <Badge tone="neutral">全天候</Badge> : <Select<SessionKind> size="sm" aria-label={`${p.symbol} 的时段规则`} value={pk.kind} onChange={(v) => patchPick(p.id, { kind: v })} options={kinds} />}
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

        {isHedge && (
          <HedgeFields
            value={hedgeValue}
            sizingManaged
            onChange={setHedge}
            strategyId={strategyId === '' ? null : Number(strategyId)}
            pairIds={pairs.filter((p) => picked.get(p.id)?.enabled).map((p) => p.id)}
            paper={mode === 'live' ? undefined : (() => {
              const pc = paperFromText(paper);
              return Number.isFinite(pc.init_equity_usd) ? pc : undefined;
            })()}
            liveAccounts={mode === 'live' ? { hl: live.hl, lt: live.lt } : undefined}
            botId={bot?.id}
          />
        )}
        {mode === 'live' ? <LiveConfigForm value={live} onChange={setLive} hedge={isHedge} sizingManaged /> : <PaperFields value={paper} onChange={setPaper} />}
        {err && (
          <p className="form-err" role="alert">
            {err}
          </p>
        )}
      </div>
    </Drawer>
  );
}
