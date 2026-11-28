import { useCallback, useEffect, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { Icon } from '../../icons';
import { api, ApiError, errorMessage } from '../../lib/api';
import { cn } from '../../lib/cn';
import { fmtBp, fmtCompact, fmtPrice } from '../../lib/format';
import { useVenues, type VenueId } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Drawer } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Checkbox, Input, Segmented, Switch } from '../../ui/controls';
import { Badge, Empty, Skeleton } from '../../ui/misc';
import { Dev } from './PairsTable';
import { devOver, marketSubLabel, sourceScope, sugLegA, sugLegAId, sugLegB, sugLegBId, type Market, type Pair, type Source, type Suggestion } from './types';

type Mode = 'suggest' | 'manual';
const keyOf = (s: Suggestion) => `${sugLegAId(s)}:${sugLegBId(s)}`;
/** 腿 A 相对腿 B 的价差（bp）。和后端 `deviation_bp` 同一个公式 */
const devBp = (pxA: number | null, pxB: number | null) => (pxA != null && pxB != null && pxA > 0 && pxB > 0 ? 1e4 * Math.log(pxA / pxB) : null);

interface Props {
  open: boolean;
  sources: Source[];
  threshold: number;
  onClose: () => void;
  onCreated: () => void;
  onOpenSources?: () => void;
}

/**
 * 新建跨交易所匹配（Leg A ↔ Leg B，支持任意两个不同交易所）：
 * 「建议」批量确认同名 / 别名候选，「手动」逐个配。永远由用户确认；后端创建时会实时校验价差。
 */
export function MatchDrawer({ open, sources, threshold, onClose, onCreated, onOpenSources }: Props) {
  const navigate = useNavigate();
  const { venueName, venueShort } = useVenues();

  // 当前已有数据源的交易所列表（去重，保序）
  const activeVenues = useMemo(() => {
    const seen: VenueId[] = [];
    for (const s of sources) {
      if (!seen.includes(s.exchange)) seen.push(s.exchange);
    }
    return seen;
  }, [sources]);

  const [venueA, setVenueA] = useState<VenueId>('');
  const [venueB, setVenueB] = useState<VenueId>('');
  const [mode, setMode] = useState<Mode>('suggest');
  const [legBSourceId, setLegBSourceId] = useState<string>('');
  const [legASourceIds, setLegASourceIds] = useState<Set<number>>(new Set());
  const [sug, setSug] = useState<Suggestion[] | null>(null);
  const [loadErr, setLoadErr] = useState<string | null>(null);
  const [tick, setTick] = useState(0);

  const sourcesA = useMemo(() => sources.filter((s) => s.exchange === venueA), [sources, venueA]);
  const sourcesB = useMemo(() => sources.filter((s) => s.exchange === venueB), [sources, venueB]);

  const initForPair = useCallback(
    (va: VenueId, vb: VenueId) => {
      const sa = sources.filter((s) => s.exchange === va);
      const sb = sources.filter((s) => s.exchange === vb);
      setVenueA(va);
      setVenueB(vb);
      setLegASourceIds(new Set((sa.some((s) => s.enabled) ? sa.filter((s) => s.enabled) : sa).map((s) => s.id)));
      setLegBSourceId(String((sb.find((s) => s.enabled) ?? sb[0])?.id ?? ''));
    },
    [sources],
  );

  // 每次打开：选前两个不同交易所初始化
  useEffect(() => {
    if (!open) return;
    setMode('suggest');
    const va = activeVenues[0] ?? '';
    const vb = activeVenues[1] ?? '';
    initForPair(va, vb);
    setTick((t) => t + 1);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  const changeVenueA = (va: VenueId) => {
    const vb = va === venueB ? (activeVenues.find((v) => v !== va) ?? '') : venueB;
    initForPair(va, vb);
  };
  const changeVenueB = (vb: VenueId) => {
    const va = vb === venueA ? (activeVenues.find((v) => v !== vb) ?? '') : venueA;
    initForPair(va, vb);
  };

  // 加载建议
  const aKey = [...legASourceIds].sort((a, b) => a - b).join(',');
  useEffect(() => {
    if (!open || !legBSourceId) {
      setSug(legBSourceId ? null : []);
      return;
    }
    let live = true;
    setSug(null);
    setLoadErr(null);
    const params = new URLSearchParams({ leg_b_source_id: legBSourceId, lt_source_id: legBSourceId });
    if (aKey) {
      params.set('leg_a_source_ids', aKey);
      params.set('hl_source_ids', aKey);
    }
    api
      .get<{ suggestions: Suggestion[] }>(`/api/market-pairs/suggestions?${params}`)
      .then((r) => live && setSug(aKey ? r.suggestions : []))
      .catch((e) => live && setLoadErr(errorMessage(e)));
    return () => {
      live = false;
    };
  }, [open, legBSourceId, aKey, tick]);

  const refresh = useCallback(() => setTick((t) => t + 1), []);
  const toggleA = (id: number) =>
    setLegASourceIds((s) => {
      const n = new Set(s);
      if (n.has(id)) n.delete(id);
      else n.add(id);
      return n;
    });

  const notEnoughVenues = activeVenues.length < 2;
  const venueOptions = activeVenues.map((v) => ({ value: v, label: venueName(v) }));

  return (
    <Drawer open={open} onClose={onClose} width={840} title="新建匹配" description="每一对都要你确认：同名不等于同一标的。创建时会实时取两边中间价，偏差超过阈值要二次确认。">
      {notEnoughVenues ? (
        <Empty
          icon="layers"
          title="至少需要两个不同交易所的数据源"
          description="跨交易所匹配需要两个不同交易所的市场目录。到「数据源」标签追加，或在账户管理里添加交易所账户（会自动派生数据源；纸面 Bot 不需要私钥，只读账户就够）。"
          actions={
            <>
              {onOpenSources && (
                <Button variant="primary" icon="plug" onClick={onOpenSources}>
                  去「数据源」
                </Button>
              )}
              <Button
                onClick={() => {
                  onClose();
                  navigate('/accounts');
                }}
              >
                去账户管理
              </Button>
            </>
          }
        />
      ) : (
        <div className="match">
          {activeVenues.length > 2 && (
            <div className="form-row">
              <Field label="腿 A 交易所">
                <Select<string> aria-label="腿 A 交易所" value={venueA} onChange={changeVenueA} options={venueOptions} />
              </Field>
              <Field label="腿 B 交易所">
                <Select<string> aria-label="腿 B 交易所" value={venueB} onChange={changeVenueB} options={venueOptions.filter((o) => o.value !== venueA)} />
              </Field>
            </div>
          )}
          <div className="match-top">
            <Field label={`${venueName(venueB)} 数据源（腿 B）`}>
              {sourcesB.length === 1 ? (
                <span className="src-fixed">{sourcesB[0].label}</span>
              ) : (
                <Select<string> aria-label={`${venueName(venueB)} 数据源`} value={legBSourceId} onChange={setLegBSourceId} options={sourcesB.map((s) => ({ value: String(s.id), label: s.label }))} />
              )}
            </Field>
            <Field label={`${venueName(venueA)} 数据源（腿 A，可多选）`}>
              <div className="src-chips">
                {sourcesA.map((s) => (
                  <button key={s.id} type="button" className={cn('src-chip', legASourceIds.has(s.id) && 'is-on')} aria-pressed={legASourceIds.has(s.id)} onClick={() => toggleA(s.id)}>
                    {legASourceIds.has(s.id) && <Icon name="check" size={12} />}
                    {sourceScope(s) || s.label}
                    <span className="muted">{s.market_count}</span>
                  </button>
                ))}
              </div>
            </Field>
          </div>
          <Segmented<Mode>
            aria-label="匹配方式"
            value={mode}
            onChange={setMode}
            options={[
              { value: 'suggest', label: '建议（同名 / 别名）', icon: 'sparkles' },
              { value: 'manual', label: '手动', icon: 'link' },
            ]}
          />
          {loadErr && <p className="form-err">{loadErr}</p>}
          {mode === 'suggest' ? (
            <SuggestPane venueA={venueA} venueB={venueB} sug={sug} threshold={threshold} onCreated={() => (onCreated(), refresh())} onDone={onClose} />
          ) : (
            <ManualPane venueA={venueA} venueB={venueB} venueShortA={venueShort(venueA)} venueShortB={venueShort(venueB)} legBSourceId={legBSourceId} legASourceIds={aKey} sug={sug} threshold={threshold} onCreated={() => (onCreated(), refresh())} />
          )}
        </div>
      )}
    </Drawer>
  );
}

// ---------------------------------------------------------------- 建议

function SuggestPane({
  venueA,
  venueB,
  sug,
  threshold,
  onCreated,
  onDone,
}: {
  venueA: VenueId;
  venueB: VenueId;
  sug: Suggestion[] | null;
  threshold: number;
  onCreated: () => void;
  onDone: () => void;
}) {
  const { venueName, byId } = useVenues();
  const [q, setQ] = useState('');
  const [onlyOk, setOnlyOk] = useState(false);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [errs, setErrs] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (!sug) return;
    const live = new Set(sug.filter((s) => !s.already_paired).map(keyOf));
    setPicked((p) => new Set([...p].filter((k) => live.has(k))));
  }, [sug]);

  const rows = useMemo(() => {
    const s = q.trim().toLowerCase();
    return (sug ?? []).filter((x) => {
      const a = sugLegA(x);
      const b = sugLegB(x);
      return (!onlyOk || x.price_ok === true) && (!s || `${b.symbol} ${a.symbol}`.toLowerCase().includes(s));
    });
  }, [sug, q, onlyOk]);

  const toggle = (k: string) =>
    setPicked((p) => {
      const n = new Set(p);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });
  const pickOk = () => setPicked(new Set((sug ?? []).filter((x) => x.price_ok === true && !x.already_paired).map(keyOf)));

  const submit = async () => {
    const chosen = (sug ?? []).filter((x) => picked.has(keyOf(x)));
    if (chosen.length === 0) return;
    const flagged = chosen.filter((x) => x.price_ok !== true);
    if (flagged.length > 0) {
      const ok = await confirm({
        title: `其中 ${flagged.length} 对价差超过 ${threshold}bp 或没有价格`,
        description: `${flagged
          .slice(0, 6)
          .map((x) => `${sugLegA(x).symbol} ↔ ${sugLegB(x).symbol}（${x.dev_bp == null ? '无价格' : fmtBp(x.dev_bp)}）`)
          .join('、')}${flagged.length > 6 ? ' 等' : ''}。请确认它们真的是同一标的，否则会在套利时亏钱。`,
        confirmText: '我已确认，继续',
        danger: true,
      });
      if (!ok) return;
    }
    setBusy(true);
    setErrs({});
    let created = 0;
    let skipped = 0;
    const failed: Record<string, string> = {};
    for (const x of chosen) {
      const k = keyOf(x);
      try {
        await api.post('/api/market-pairs', {
          leg_a_market_id: sugLegAId(x),
          leg_b_market_id: sugLegBId(x),
          confirm_deviation: x.price_ok !== true,
        });
        created += 1;
      } catch (e) {
        if (e instanceof ApiError && e.code === 'pair_exists') skipped += 1;
        else failed[k] = e instanceof ApiError && e.code === 'deviation_high' ? `实时价差 ${fmtBp(e.details?.dev_bp as number)} 超过阈值，请到「手动」里确认` : errorMessage(e);
      }
    }
    setBusy(false);
    setErrs(failed);
    setPicked(new Set(Object.keys(failed)));
    if (created > 0 || skipped > 0) onCreated();
    const nFail = Object.keys(failed).length;
    if (nFail === 0) {
      toast.success(`已创建 ${created} 对${skipped ? `，${skipped} 对之前已存在` : ''}`);
      onDone();
    } else {
      toast.warning({ title: `创建 ${created} 对，失败 ${nFail} 对`, description: '失败的行保持选中，原因写在行下面。' });
    }
  };

  if (!sug) {
    return (
      <div className="ov-skel">
        <Skeleton h={44} />
        <Skeleton h={44} />
        <Skeleton h={44} />
      </div>
    );
  }
  if (sug.length === 0) {
    return <Empty icon="search" title="没有同名 / 别名候选" description="这两边的市场里没有名字对得上的可交易市场。可以去「手动」里自己配，或者换一个 / 多选几个数据源。" />;
  }

  const scopeDefaultA = byId(venueA)?.source_schema.scope_placeholder ?? '主市场';
  const scopeDefaultB = byId(venueB)?.source_schema.scope_placeholder ?? '主市场';

  return (
    <div className="sug">
      <div className="sug-bar">
        <Input icon="search" size="sm" clearable value={q} onChange={setQ} placeholder="搜索市场" aria-label="搜索建议" className="rank-search" />
        <label className="sug-only">
          <Switch aria-label="只看价差正常的" checked={onlyOk} onChange={setOnlyOk} />
          <span>只看价差正常</span>
        </label>
        <Button size="sm" variant="ghost" onClick={pickOk}>
          勾选所有价差正常的
        </Button>
        {picked.size > 0 && (
          <Button size="sm" variant="ghost" onClick={() => setPicked(new Set())}>
            清除选择
          </Button>
        )}
      </div>
      <div className="tbl-wrap sug-wrap">
        <table className="tbl sug-tbl">
          <thead>
            <tr>
              <th className="c-chk" aria-label="选择" />
              <th>{venueName(venueB)}（腿 B）</th>
              <th>{venueName(venueA)} 候选（腿 A）</th>
              <th className="num">价差</th>
              <th className="num">24h 成交额</th>
              <th>关系</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((x, i) => {
              const k = keyOf(x);
              const a = sugLegA(x);
              const b = sugLegB(x);
              const first = i === 0 || sugLegBId(rows[i - 1]) !== sugLegBId(x);
              const over = devOver(x.dev_bp, threshold);
              const subA = marketSubLabel(a, scopeDefaultA);
              const subB = marketSubLabel(b, scopeDefaultB);
              return (
                <tr key={k} className={cn(first && 'sug-first', x.already_paired && 'is-off')} data-selected={picked.has(k) || undefined}>
                  <td className="c-chk">
                    <Checkbox aria-label={`选择 ${a.symbol} ↔ ${b.symbol}`} checked={picked.has(k)} disabled={x.already_paired || busy} onChange={() => toggle(k)} />
                  </td>
                  <td>
                    {first && (
                      <>
                        <div className="mk-name">{b.symbol}</div>
                        <div className="mk-sub muted">
                          {subB ? `${subB} · ` : ''}
                          {fmtPrice(b.mark_px)}
                        </div>
                      </>
                    )}
                  </td>
                  <td>
                    <div className="mk-name">{a.symbol}</div>
                    <div className="mk-sub muted">
                      {subA ? `${subA} · ` : ''}
                      {fmtPrice(a.mark_px)}
                    </div>
                    {errs[k] && (
                      <div className="field-err mk-err" role="alert">
                        {errs[k]}
                      </div>
                    )}
                  </td>
                  <td className="num">
                    <Dev dev={x.dev_bp} threshold={threshold} />
                    {over === true && <div className="mk-sub dev-bad">超阈值</div>}
                    {over === null && <div className="mk-sub muted">无价格</div>}
                  </td>
                  <td className="num mono-sm">
                    ${fmtCompact(a.day_ntl_vlm)} / ${fmtCompact(b.day_ntl_vlm)}
                  </td>
                  <td>
                    {x.already_paired ? <Badge tone="accent">已匹配</Badge> : x.reason === 'alias' ? <Badge tone="info">别名</Badge> : <Badge tone="neutral">同名</Badge>}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      <div className="match-foot">
        <span className="muted">
          共 {sug.length} 个候选 · 已选 <b>{picked.size}</b> 个
        </span>
        <Button variant="primary" icon="link" disabled={picked.size === 0} loading={busy} onClick={() => void submit()}>
          确认匹配{picked.size ? `（${picked.size}）` : ''}
        </Button>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------- 手动

interface ServerDevDetails {
  dev_bp: number;
  basis: string;
  leg_a_px?: number;
  leg_b_px?: number;
  hl_px?: number;
  lt_px?: number;
}

function ManualPane({
  venueA,
  venueB,
  venueShortA,
  venueShortB,
  legBSourceId,
  legASourceIds,
  sug,
  threshold,
  onCreated,
}: {
  venueA: VenueId;
  venueB: VenueId;
  venueShortA: string;
  venueShortB: string;
  legBSourceId: string;
  legASourceIds: string;
  sug: Suggestion[] | null;
  threshold: number;
  onCreated: () => void;
}) {
  const { venueName, byId } = useVenues();
  const [bMarkets, setBMarkets] = useState<Market[] | null>(null);
  const [bq, setBq] = useState('');
  const [onlyFree, setOnlyFree] = useState(false);
  const [pickedB, setPickedB] = useState<Market | null>(null);
  const [pickedA, setPickedA] = useState<Market | null>(null);
  const [aq, setAq] = useState('');
  const [foundA, setFoundA] = useState<Market[] | null>(null);
  const [symbol, setSymbol] = useState('');
  const [note, setNote] = useState('');
  const [confirmed, setConfirmed] = useState(false);
  const [serverDev, setServerDev] = useState<ServerDevDetails | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  const reloadB = useCallback(() => {
    if (!legBSourceId) return;
    api
      .get<{ markets: Market[] }>(`/api/markets?source_ids=${legBSourceId}&status=tradable&limit=500`)
      .then((r) => setBMarkets(r.markets))
      .catch((e) => setErr(errorMessage(e)));
  }, [legBSourceId]);
  useEffect(() => {
    setBMarkets(null);
    setPickedB(null);
    setPickedA(null);
    reloadB();
  }, [reloadB]);

  useEffect(() => {
    if (!aq.trim() || !legASourceIds) {
      setFoundA(null);
      return;
    }
    let live = true;
    const h = window.setTimeout(() => {
      api
        .get<{ markets: Market[] }>(`/api/markets?exchange=${encodeURIComponent(venueA)}&source_ids=${legASourceIds}&status=tradable&q=${encodeURIComponent(aq.trim())}&limit=30`)
        .then((r) => live && setFoundA(r.markets))
        .catch(() => live && setFoundA([]));
    }, 250);
    return () => {
      live = false;
      window.clearTimeout(h);
    };
  }, [aq, legASourceIds, venueA]);

  const selectB = (m: Market) => {
    setPickedB(m);
    setPickedA(null);
    setSymbol(m.base);
    setNote('');
    setConfirmed(false);
    setServerDev(null);
    setErr(null);
  };
  const selectA = (m: Market) => {
    setPickedA(m);
    setConfirmed(false);
    setServerDev(null);
    setErr(null);
  };

  const bRows = useMemo(() => {
    const s = bq.trim().toLowerCase();
    return (bMarkets ?? []).filter((m) => (!onlyFree || m.pair_count === 0) && (!s || m.symbol.toLowerCase().includes(s)));
  }, [bMarkets, bq, onlyFree]);

  const candidates: Market[] = useMemo(() => {
    if (!pickedB) return [];
    const same = (sug ?? []).filter((s) => sugLegBId(s) === pickedB.id).map(sugLegA);
    const ids = new Set(same.map((m) => m.id));
    return [...same, ...(foundA ?? []).filter((m) => !ids.has(m.id))];
  }, [pickedB, sug, foundA]);
  const sameCount = pickedB ? (sug ?? []).filter((s) => sugLegBId(s) === pickedB.id).length : 0;

  const dev = pickedA && pickedB ? devBp(pickedA.mark_px, pickedB.mark_px) : null;
  const over = pickedA && pickedB ? devOver(dev, threshold) : null;
  const needConfirm = over !== false || serverDev != null;

  const submit = async () => {
    if (!pickedA || !pickedB) return;
    if (needConfirm && !confirmed) {
      setErr('价差超过阈值（或没有价格）：请勾选「我已确认是同一标的」');
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      await api.post<Pair>('/api/market-pairs', {
        leg_a_market_id: pickedA.id,
        leg_b_market_id: pickedB.id,
        symbol: symbol.trim() || undefined,
        note,
        confirm_deviation: needConfirm && confirmed,
      });
      toast.success(`已匹配 ${pickedA.symbol} ↔ ${pickedB.symbol}`);
      onCreated();
      reloadB();
      setPickedA(null);
      setConfirmed(false);
      setServerDev(null);
    } catch (e) {
      if (e instanceof ApiError && (e.code === 'deviation_high' || e.code === 'no_price') && e.details) {
        setServerDev(e.details as unknown as ServerDevDetails);
        setConfirmed(false);
      }
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const nameA = venueName(venueA);
  const nameB = venueName(venueB);
  const scopeDefaultA = byId(venueA)?.source_schema.scope_placeholder ?? '主市场';
  const scopeDefaultB = byId(venueB)?.source_schema.scope_placeholder ?? '主市场';

  return (
    <div className="manual">
      <div className="match-grid">
        <section className="pick" aria-label={`${nameB} 市场`}>
          <header className="pick-hd">
            <span className="pick-title">1 · 选一个 {nameB} 市场（腿 B）</span>
            <label className="sug-only">
              <Switch aria-label="只看未匹配的" checked={onlyFree} onChange={setOnlyFree} />
              <span>只看未匹配</span>
            </label>
          </header>
          <Input icon="search" size="sm" clearable value={bq} onChange={setBq} placeholder={`搜索 ${nameB} 市场`} aria-label={`搜索 ${nameB} 市场`} />
          <div className="pick-list" role="listbox" aria-label={`${nameB} 市场列表`}>
            {!bMarkets ? (
              <Skeleton h={36} />
            ) : bRows.length === 0 ? (
              <p className="muted pick-empty">没有符合条件的市场</p>
            ) : (
              bRows.map((m) => (
                <button key={m.id} type="button" role="option" aria-selected={pickedB?.id === m.id} className={cn('pick-item', pickedB?.id === m.id && 'is-on')} onClick={() => selectB(m)}>
                  <span className="pick-main">
                    <b>{m.symbol}</b>
                    {marketSubLabel(m, scopeDefaultB) && <span className="muted">{marketSubLabel(m, scopeDefaultB)}</span>}
                  </span>
                  <span className="pick-side mono-sm">
                    {fmtPrice(m.mark_px)}
                    {m.pair_count > 0 && <Badge tone="accent">×{m.pair_count}</Badge>}
                  </span>
                </button>
              ))
            )}
          </div>
        </section>

        <section className="pick" aria-label={`${nameA} 市场`}>
          <header className="pick-hd">
            <span className="pick-title">2 · 选对应的 {nameA} 市场（腿 A）</span>
          </header>
          <Input icon="search" size="sm" clearable value={aq} onChange={setAq} placeholder={pickedB ? `搜索其他 ${nameA} 市场` : `先选左边的 ${nameB} 市场`} aria-label={`搜索 ${nameA} 市场`} disabled={!pickedB} />
          <div className="pick-list" role="listbox" aria-label={`${nameA} 候选列表`}>
            {!pickedB ? (
              <p className="muted pick-empty">选了左边的市场，这里会先列出同名 / 别名的候选。</p>
            ) : candidates.length === 0 ? (
              <p className="muted pick-empty">没有同名候选，试试上面的搜索框。</p>
            ) : (
              candidates.map((m, i) => {
                const d = devBp(m.mark_px, pickedB.mark_px);
                return (
                  <button key={m.id} type="button" role="option" aria-selected={pickedA?.id === m.id} className={cn('pick-item', pickedA?.id === m.id && 'is-on', i === sameCount && sameCount > 0 && 'pick-split')} onClick={() => selectA(m)}>
                    <span className="pick-main">
                      <b>{m.symbol}</b>
                      {marketSubLabel(m, scopeDefaultA) && <span className="muted">{marketSubLabel(m, scopeDefaultA)}</span>}
                      {i < sameCount && <Badge tone="neutral">同名</Badge>}
                    </span>
                    <span className="pick-side mono-sm">
                      {fmtPrice(m.mark_px)}
                      <Dev dev={d} threshold={threshold} />
                    </span>
                  </button>
                );
              })
            )}
          </div>
        </section>
      </div>

      {pickedB && pickedA && (
        <div className="confirm-box">
          <div className="confirm-line">
            <span>
              <b>{pickedA.symbol}</b> <span className="muted">{venueShortA} · {fmtPrice(pickedA.mark_px)}</span>
            </span>
            <Icon name="link" size={15} />
            <span>
              <b>{pickedB.symbol}</b> <span className="muted">{venueShortB} · {fmtPrice(pickedB.mark_px)}</span>
            </span>
            <span className="confirm-dev">
              同步价价差 <Dev dev={dev} threshold={threshold} />
            </span>
          </div>
          {(needConfirm || serverDev) && (
            <div className="callout callout-bad" role="alert">
              {serverDev ? (
                <>
                  实时价差 <b>{fmtBp(serverDev.dev_bp)}</b>（{serverDev.basis === 'mid' ? '实时中间价' : '同步标记价'}：{venueShortA} {fmtPrice(serverDev.leg_a_px ?? serverDev.hl_px)} / {venueShortB} {fmtPrice(serverDev.leg_b_px ?? serverDev.lt_px)}），超过 {threshold}bp 阈值。
                </>
              ) : dev == null ? (
                <>其中一边没有价格，无法校验价差。</>
              ) : (
                <>
                  两边价差 <b>{fmtBp(dev)}</b>，超过 {threshold}bp 阈值：名字像不代表是同一标的，很可能不是。
                </>
              )}
              <label className="confirm-check">
                <Checkbox aria-label="我已确认是同一标的" checked={confirmed} onChange={setConfirmed} />
                <span>我已确认是同一标的</span>
              </label>
            </div>
          )}
          <div className="form-row">
            <Field label="品种名">
              <Input aria-label="品种名" value={symbol} onChange={setSymbol} />
            </Field>
            <Field label="备注（可选）">
              <Input aria-label="备注" value={note} onChange={setNote} />
            </Field>
          </div>
        </div>
      )}
      {err && (
        <p className="form-err" role="alert">
          {err}
        </p>
      )}
      <div className="match-foot">
        <span className="muted">{pickedB && pickedA ? '确认后会再实时取一次两边中间价校验。' : '选好两边的市场后确认。'}</span>
        <Button variant="primary" icon="link" disabled={!pickedB || !pickedA} loading={busy} onClick={() => void submit()}>
          确认匹配
        </Button>
      </div>
    </div>
  );
}
