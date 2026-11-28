import { useEffect, useMemo, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { PairLabel } from '../../components/VenueBadge';
import { api, errorMessage } from '../../lib/api';
import { useVenues } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Modal } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Checkbox } from '../../ui/controls';
import { Badge, Empty } from '../../ui/misc';
import { STATE_LABEL, marketScope, pairLegA, pairLegB } from '../markets/types';
import { SESSION_KIND_LABEL, type Pair, type SessionKind, type Strategy } from './types';

function defaultKind(p: Pair): SessionKind {
  const legA = pairLegA(p);
  const extraKind = legA.extra?.default_session_kind;
  if (extraKind === 'nyse' || extraKind === '24x7') return extraKind;
  return marketScope(legA) === '' ? '24x7' : 'nyse';
}

/** 选择模板观察哪些匹配对（只能选「市场目录」里已经确认的），并为每个对指定时段类型 */
export function WatchModal({ open, onClose, strategy, pairs, onSaved }: { open: boolean; onClose: () => void; strategy: Strategy; pairs: Pair[]; onSaved: () => Promise<void> | void }) {
  const { venueShort } = useVenues();
  const [picked, setPicked] = useState<Map<number, SessionKind>>(new Map());
  const [venuePair, setVenuePair] = useState<string>('all');
  const [busy, setBusy] = useState(false);

  const latest = useRef(strategy);
  latest.current = strategy;
  useEffect(() => {
    if (open) {
      setPicked(new Map(latest.current.watch.map((w) => [w.market_pair_id, w.session_kind])));
      setVenuePair('all');
    }
  }, [open]);

  const venuePairOptions = useMemo(() => {
    const seen = new Map<string, string>();
    for (const p of pairs) {
      const a = pairLegA(p);
      const b = pairLegB(p);
      const key = `${a.exchange}::${b.exchange}`;
      if (!seen.has(key)) seen.set(key, `${venueShort(a.exchange)} ↔ ${venueShort(b.exchange)}`);
    }
    return [{ value: 'all', label: '全部交易所组合' }, ...Array.from(seen.entries()).map(([value, label]) => ({ value, label }))];
  }, [pairs, venueShort]);

  const shownPairs = useMemo(
    () =>
      venuePair === 'all'
        ? pairs
        : pairs.filter((p) => `${pairLegA(p).exchange}::${pairLegB(p).exchange}` === venuePair),
    [pairs, venuePair],
  );

  const toggle = (p: Pair, on: boolean) =>
    setPicked((m) => {
      const n = new Map(m);
      if (on) n.set(p.id, defaultKind(p));
      else n.delete(p.id);
      return n;
    });

  const save = async () => {
    setBusy(true);
    try {
      const items = pairs.filter((p) => picked.has(p.id)).map((p) => ({ pair_id: p.id, session_kind: picked.get(p.id) }));
      await api.put(`/api/strategies/${strategy.id}/watch`, { items });
      toast.success(items.length ? `已设置观察 ${items.length} 个匹配对` : '已清空观察对，监控已停止');
      await onSaved();
      onClose();
    } catch (e) {
      toast.error({ title: '保存失败', description: errorMessage(e) });
    } finally {
      setBusy(false);
    }
  };

  const kinds = (Object.keys(SESSION_KIND_LABEL) as SessionKind[]).map((k) => ({ value: k, label: SESSION_KIND_LABEL[k] }));

  return (
    <Modal
      open={open}
      onClose={() => !busy && onClose()}
      width={640}
      title="编辑观察对"
      description="观察 = 连上两边行情实时算信号，不下单。每个对要选交易时段规则：美股永续按美股时段，币种全天候。"
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" loading={busy} onClick={() => void save()}>
            保存（{picked.size}）
          </Button>
        </>
      }
    >
      {pairs.length === 0 ? (
        <Empty
          icon="link"
          title="还没有匹配对"
          description="先在「市场目录」里把跨交易所市场逐个确认匹配——这里不会按名字去猜。"
          actions={
            <Link to="/markets" onClick={onClose}>
              <Button variant="primary" icon="link">
                去市场目录
              </Button>
            </Link>
          }
        />
      ) : (
        <div className="form-stack">
          {venuePairOptions.length > 2 && <Select<string> size="sm" prefix="交易所组合" aria-label="按交易所组合筛选" value={venuePair} onChange={setVenuePair} options={venuePairOptions} />}
          <ul className="wm">
            {shownPairs.map((p) => {
              const legA = pairLegA(p);
              const legB = pairLegB(p);
              const on = picked.has(p.id);
              const kind = picked.get(p.id) ?? defaultKind(p);
              return (
                <li key={p.id} className={on ? 'is-on' : undefined}>
                  <label className="wm-pick">
                    <Checkbox aria-label={`观察 ${p.symbol}`} checked={on} onChange={(v) => toggle(p, v)} />
                    <span className="wm-name">
                      <span className="mk-name">
                        {p.symbol}
                        {p.state !== 'active' && <Badge tone="warn">{STATE_LABEL[p.state]}</Badge>}
                      </span>
                      <span className="mk-sub muted">
                        <PairLabel legA={{ venue: legA.exchange, symbol: legA.symbol }} legB={{ venue: legB.exchange, symbol: legB.symbol }} compact />
                      </span>
                    </span>
                  </label>
                  <div className="wm-kind">
                    <Select<SessionKind> size="sm" aria-label={`${p.symbol} 的时段规则`} value={kind} onChange={(v) => on && setPicked((m) => new Map(m).set(p.id, v))} options={kinds} disabled={!on} />
                    {on && kind === '24x7' && <span className="muted wm-warn">参数按美股调的，币种上没验证过</span>}
                  </div>
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </Modal>
  );
}
