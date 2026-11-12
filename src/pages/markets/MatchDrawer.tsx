import { useCallback, useEffect, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { Icon } from '../../icons';
import { api, ApiError, errorMessage } from '../../lib/api';
import { cn } from '../../lib/cn';
import { fmtBp, fmtCompact, fmtPrice } from '../../lib/format';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Drawer } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Checkbox, Input, Segmented, Switch } from '../../ui/controls';
import { Badge, Empty, Skeleton } from '../../ui/misc';
import { Dev } from './PairsTable';
import { devOver, type Market, type Pair, type Source, type Suggestion } from './types';

type Mode = 'suggest' | 'manual';
const keyOf = (s: { hl_market_id: number; lt_market_id: number }) => `${s.hl_market_id}:${s.lt_market_id}`;
/** HL 相对 Lighter 的价差（bp）。和后端的 `deviation_bp` 同一个公式 */
const devBp = (hl: number | null, lt: number | null) => (hl != null && lt != null && hl > 0 && lt > 0 ? 1e4 * Math.log(hl / lt) : null);

interface Props {
  open: boolean;
  sources: Source[];
  threshold: number;
  onClose: () => void;
  /** 创建了至少一对之后（让页面重新加载匹配对） */
  onCreated: () => void;
  /** 没有数据源时的出路：关掉这个抽屉、切到页面的「数据源」标签 */
  onOpenSources?: () => void;
}

/** 新建匹配：「建议」批量确认同名候选，「手动」逐个配（别名、不同名的市场）。永远由用户确认；后端创建时会再实时校验价差。 */
export function MatchDrawer({ open, sources, threshold, onClose, onCreated, onOpenSources }: Props) {
  const navigate = useNavigate();
  const ltSources = useMemo(() => sources.filter((s) => s.exchange === 'lighter'), [sources]);
  const hlSources = useMemo(() => sources.filter((s) => s.exchange === 'hyperliquid'), [sources]);

  const [mode, setMode] = useState<Mode>('suggest');
  const [ltId, setLtId] = useState<string>('');
  const [hlIds, setHlIds] = useState<Set<number>>(new Set());
  const [sug, setSug] = useState<Suggestion[] | null>(null);
  const [loadErr, setLoadErr] = useState<string | null>(null);
  const [tick, setTick] = useState(0);

  // 每次打开：重置选择（默认 = 第一个 Lighter 数据源 + 全部已启用的 HL 数据源）
  useEffect(() => {
    if (!open) return;
    setMode('suggest');
    setLtId(String((ltSources.find((s) => s.enabled) ?? ltSources[0])?.id ?? ''));
    setHlIds(new Set(hlSources.filter((s) => s.enabled).map((s) => s.id)));
    setTick((t) => t + 1);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  // 加载建议
  const hlKey = [...hlIds].sort((a, b) => a - b).join(',');
  useEffect(() => {
    if (!open || !ltId) {
      setSug(ltId ? null : []);
      return;
    }
    let live = true;
    setSug(null);
    setLoadErr(null);
    const params = new URLSearchParams({ lt_source_id: ltId });
    if (hlKey) params.set('hl_source_ids', hlKey);
    api
      .get<{ suggestions: Suggestion[] }>(`/api/market-pairs/suggestions?${params}`)
      .then((r) => live && setSug(hlKey ? r.suggestions : []))
      .catch((e) => live && setLoadErr(errorMessage(e)));
    return () => {
      live = false;
    };
  }, [open, ltId, hlKey, tick]);

  const refresh = useCallback(() => setTick((t) => t + 1), []);
  const toggleHl = (id: number) =>
    setHlIds((s) => {
      const n = new Set(s);
      if (n.has(id)) n.delete(id);
      else n.add(id);
      return n;
    });

  const noSources = ltSources.length === 0 || hlSources.length === 0;

  return (
    <Drawer open={open} onClose={onClose} width={820} title="新建匹配" description="每一对都要你确认：同名不等于同一标的。创建时会实时取两边中间价，偏差超过阈值要二次确认。">
      {noSources ? (
        <Empty
          icon="layers"
          title="需要两边都有数据源"
          description={`还缺 ${ltSources.length === 0 ? 'Lighter' : 'Hyperliquid'} 的数据源：到「数据源」标签追加，或先在账户管理里添加对应交易所的账户（会自动派生数据源；纸面 Bot 不需要私钥，只读账户就够）。`}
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
          <div className="match-top">
            <Field label="Lighter 数据源">
              {ltSources.length === 1 ? (
                <span className="src-fixed">{ltSources[0].label}</span>
              ) : (
                <Select<string> aria-label="Lighter 数据源" value={ltId} onChange={setLtId} options={ltSources.map((s) => ({ value: String(s.id), label: s.label }))} />
              )}
            </Field>
            <Field label="Hyperliquid 数据源（可多选）">
              <div className="src-chips">
                {hlSources.map((s) => (
                  <button key={s.id} type="button" className={cn('src-chip', hlIds.has(s.id) && 'is-on')} aria-pressed={hlIds.has(s.id)} onClick={() => toggleHl(s.id)}>
                    {hlIds.has(s.id) && <Icon name="check" size={12} />}
                    {s.dex || '主 dex'}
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
            <SuggestPane sug={sug} threshold={threshold} onCreated={() => (onCreated(), refresh())} onDone={onClose} />
          ) : (
            <ManualPane ltId={ltId} hlIds={hlKey} sug={sug} threshold={threshold} onCreated={() => (onCreated(), refresh())} />
          )}
        </div>
      )}
    </Drawer>
  );
}

// ---------------------------------------------------------------- 建议

function SuggestPane({ sug, threshold, onCreated, onDone }: { sug: Suggestion[] | null; threshold: number; onCreated: () => void; onDone: () => void }) {
  const [q, setQ] = useState('');
  const [onlyOk, setOnlyOk] = useState(false);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [errs, setErrs] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);

  // 建议重新加载后，丢掉已经不存在 / 已配过的选择
  useEffect(() => {
    if (!sug) return;
    const live = new Set(sug.filter((s) => !s.already_paired).map(keyOf));
    setPicked((p) => new Set([...p].filter((k) => live.has(k))));
  }, [sug]);

  const rows = useMemo(() => {
    const s = q.trim().toLowerCase();
    return (sug ?? []).filter((x) => (!onlyOk || x.price_ok === true) && (!s || `${x.lt.symbol} ${x.hl.symbol}`.toLowerCase().includes(s)));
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
          .map((x) => `${x.hl.symbol} ↔ ${x.lt.symbol}（${x.dev_bp == null ? '无价格' : fmtBp(x.dev_bp)}）`)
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
        // 只有用户在上面确认过的"异常"行才带 confirm_deviation；正常行如果实时价差超阈值，让后端拒绝
        await api.post('/api/market-pairs', { hl_market_id: x.hl_market_id, lt_market_id: x.lt_market_id, confirm_deviation: x.price_ok !== true });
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
              <th>Lighter</th>
              <th>Hyperliquid 候选</th>
              <th className="num">价差</th>
              <th className="num">24h 成交额</th>
              <th>关系</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((x, i) => {
              const k = keyOf(x);
              const first = i === 0 || rows[i - 1].lt_market_id !== x.lt_market_id;
              const over = devOver(x.dev_bp, threshold);
              return (
                <tr key={k} className={cn(first && 'sug-first', x.already_paired && 'is-off')} data-selected={picked.has(k) || undefined}>
                  <td className="c-chk">
                    <Checkbox aria-label={`选择 ${x.hl.symbol} ↔ ${x.lt.symbol}`} checked={picked.has(k)} disabled={x.already_paired || busy} onChange={() => toggle(k)} />
                  </td>
                  <td>
                    {first && (
                      <>
                        <div className="mk-name">{x.lt.symbol}</div>
                        <div className="mk-sub muted">
                          #{x.lt.ext_id} · {fmtPrice(x.lt.mark_px)}
                        </div>
                      </>
                    )}
                  </td>
                  <td>
                    <div className="mk-name">{x.hl.symbol}</div>
                    <div className="mk-sub muted">
                      {x.hl.dex || '主 dex'} · {fmtPrice(x.hl.mark_px)}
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
                    ${fmtCompact(x.hl.day_ntl_vlm)} / ${fmtCompact(x.lt.day_ntl_vlm)}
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

function ManualPane({ ltId, hlIds, sug, threshold, onCreated }: { ltId: string; hlIds: string; sug: Suggestion[] | null; threshold: number; onCreated: () => void }) {
  const [ltMarkets, setLtMarkets] = useState<Market[] | null>(null);
  const [lq, setLq] = useState('');
  const [onlyFree, setOnlyFree] = useState(false);
  const [lt, setLt] = useState<Market | null>(null);
  const [hl, setHl] = useState<Market | null>(null);
  const [hq, setHq] = useState('');
  const [found, setFound] = useState<Market[] | null>(null);
  const [symbol, setSymbol] = useState('');
  const [note, setNote] = useState('');
  const [confirmed, setConfirmed] = useState(false);
  const [serverDev, setServerDev] = useState<{ dev_bp: number; basis: string; hl_px: number; lt_px: number } | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  // Lighter 的全部可交易市场
  const reloadLt = useCallback(() => {
    if (!ltId) return;
    api
      .get<{ markets: Market[] }>(`/api/markets?source_ids=${ltId}&status=tradable&limit=500`)
      .then((r) => setLtMarkets(r.markets))
      .catch((e) => setErr(errorMessage(e)));
  }, [ltId]);
  useEffect(() => {
    setLtMarkets(null);
    setLt(null);
    setHl(null);
    reloadLt();
  }, [reloadLt]);

  // 在已选 HL 数据源里搜索其他市场
  useEffect(() => {
    if (!hq.trim() || !hlIds) {
      setFound(null);
      return;
    }
    let live = true;
    const h = window.setTimeout(() => {
      api
        .get<{ markets: Market[] }>(`/api/markets?exchange=hyperliquid&source_ids=${hlIds}&status=tradable&q=${encodeURIComponent(hq.trim())}&limit=30`)
        .then((r) => live && setFound(r.markets))
        .catch(() => live && setFound([]));
    }, 250);
    return () => {
      live = false;
      window.clearTimeout(h);
    };
  }, [hq, hlIds]);

  const pickLt = (m: Market) => {
    setLt(m);
    setHl(null);
    setSymbol(m.base);
    setNote('');
    setConfirmed(false);
    setServerDev(null);
    setErr(null);
  };
  const pickHl = (m: Market) => {
    setHl(m);
    setConfirmed(false);
    setServerDev(null);
    setErr(null);
  };

  const ltRows = useMemo(() => {
    const s = lq.trim().toLowerCase();
    return (ltMarkets ?? []).filter((m) => (!onlyFree || m.pair_count === 0) && (!s || m.symbol.toLowerCase().includes(s)));
  }, [ltMarkets, lq, onlyFree]);

  // 同名候选置顶，其次是搜索结果（去重）
  const candidates: Market[] = useMemo(() => {
    if (!lt) return [];
    const same = (sug ?? []).filter((s) => s.lt_market_id === lt.id).map((s) => s.hl);
    const ids = new Set(same.map((m) => m.id));
    return [...same, ...(found ?? []).filter((m) => !ids.has(m.id))];
  }, [lt, sug, found]);
  const sameCount = lt ? (sug ?? []).filter((s) => s.lt_market_id === lt.id).length : 0;

  const dev = hl && lt ? devBp(hl.mark_px, lt.mark_px) : null;
  const over = hl && lt ? devOver(dev, threshold) : null;
  const needConfirm = over !== false || serverDev != null;

  const submit = async () => {
    if (!hl || !lt) return;
    if (needConfirm && !confirmed) {
      setErr('价差超过阈值（或没有价格）：请勾选「我已确认是同一标的」');
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      await api.post<Pair>('/api/market-pairs', { hl_market_id: hl.id, lt_market_id: lt.id, symbol: symbol.trim() || undefined, note, confirm_deviation: needConfirm && confirmed });
      toast.success(`已匹配 ${hl.symbol} ↔ ${lt.symbol}`);
      onCreated();
      reloadLt();
      setHl(null);
      setConfirmed(false);
      setServerDev(null);
    } catch (e) {
      if (e instanceof ApiError && (e.code === 'deviation_high' || e.code === 'no_price') && e.details) {
        // 同步价看着正常，但实时价差超了阈值：把实时数字亮出来，要求二次确认
        setServerDev(e.details as unknown as { dev_bp: number; basis: string; hl_px: number; lt_px: number });
        setConfirmed(false);
      }
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="manual">
      <div className="match-grid">
        <section className="pick" aria-label="Lighter 市场">
          <header className="pick-hd">
            <span className="pick-title">1 · 选一个 Lighter 市场</span>
            <label className="sug-only">
              <Switch aria-label="只看未匹配的" checked={onlyFree} onChange={setOnlyFree} />
              <span>只看未匹配</span>
            </label>
          </header>
          <Input icon="search" size="sm" clearable value={lq} onChange={setLq} placeholder="搜索 Lighter 市场" aria-label="搜索 Lighter 市场" />
          <div className="pick-list" role="listbox" aria-label="Lighter 市场列表">
            {!ltMarkets ? (
              <Skeleton h={36} />
            ) : ltRows.length === 0 ? (
              <p className="muted pick-empty">没有符合条件的市场</p>
            ) : (
              ltRows.map((m) => (
                <button key={m.id} type="button" role="option" aria-selected={lt?.id === m.id} className={cn('pick-item', lt?.id === m.id && 'is-on')} onClick={() => pickLt(m)}>
                  <span className="pick-main">
                    <b>{m.symbol}</b>
                    <span className="muted">#{m.ext_id}</span>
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

        <section className="pick" aria-label="Hyperliquid 市场">
          <header className="pick-hd">
            <span className="pick-title">2 · 选对应的 Hyperliquid 市场</span>
          </header>
          <Input icon="search" size="sm" clearable value={hq} onChange={setHq} placeholder={lt ? `搜索其他 HL 市场（如 GOLD）` : '先选左边的 Lighter 市场'} aria-label="搜索 Hyperliquid 市场" disabled={!lt} />
          <div className="pick-list" role="listbox" aria-label="Hyperliquid 候选列表">
            {!lt ? (
              <p className="muted pick-empty">选了左边的市场，这里会先列出同名 / 别名的候选。</p>
            ) : candidates.length === 0 ? (
              <p className="muted pick-empty">没有同名候选，试试上面的搜索框。</p>
            ) : (
              candidates.map((m, i) => {
                const d = devBp(m.mark_px, lt.mark_px);
                return (
                  <button key={m.id} type="button" role="option" aria-selected={hl?.id === m.id} className={cn('pick-item', hl?.id === m.id && 'is-on', i === sameCount && sameCount > 0 && 'pick-split')} onClick={() => pickHl(m)}>
                    <span className="pick-main">
                      <b>{m.symbol}</b>
                      <span className="muted">{m.dex || '主 dex'}</span>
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

      {lt && hl && (
        <div className="confirm-box">
          <div className="confirm-line">
            <span>
              <b>{hl.symbol}</b> <span className="muted">{fmtPrice(hl.mark_px)}</span>
            </span>
            <Icon name="link" size={15} />
            <span>
              <b>{lt.symbol}</b> <span className="muted">{fmtPrice(lt.mark_px)}</span>
            </span>
            <span className="confirm-dev">
              同步价价差 <Dev dev={dev} threshold={threshold} />
            </span>
          </div>
          {(needConfirm || serverDev) && (
            <div className="callout callout-bad" role="alert">
              {serverDev ? (
                <>
                  实时价差 <b>{fmtBp(serverDev.dev_bp)}</b>（{serverDev.basis === 'mid' ? '实时中间价' : '同步标记价'}：HL {fmtPrice(serverDev.hl_px)} / Lighter {fmtPrice(serverDev.lt_px)}），超过 {threshold}bp 阈值。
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
        <span className="muted">{lt && hl ? '确认后会再实时取一次两边中间价校验。' : '选好两边的市场后确认。'}</span>
        <Button variant="primary" icon="link" disabled={!lt || !hl} loading={busy} onClick={() => void submit()}>
          确认匹配
        </Button>
      </div>
    </div>
  );
}
