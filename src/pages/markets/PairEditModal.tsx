import { useEffect, useState } from 'react';
import { VenueBadge } from '../../components/VenueBadge';
import { api, errorMessage } from '../../lib/api';
import { fmtBp, fmtPrice, fmtTime } from '../../lib/format';
import { useVenues } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { toast } from '../../ui/Toast';
import { Input, Segmented } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import { STATE_LABEL, marketStatus, marketSubLabel, pairLegA, pairLegB, type Pair, type PairState } from './types';

/** 编辑一个匹配对：品种名、状态（启用 / 暂缓 / 黑名单）、备注。两边的市场本身不能改——要换请解除后重新匹配。 */
export function PairEditModal({ pair, onClose, onSaved }: { pair: Pair | null; onClose: () => void; onSaved: (p: Pair) => void }) {
  const { byId } = useVenues();
  const [symbol, setSymbol] = useState('');
  const [state, setState] = useState<PairState>('active');
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  useEffect(() => {
    if (!pair) return;
    setSymbol(pair.symbol);
    setState(pair.state);
    setNote(pair.note);
    setErr(null);
    setBusy(false);
  }, [pair]);

  const [shown, setShown] = useState<Pair | null>(pair);
  useEffect(() => {
    if (pair) setShown(pair);
  }, [pair]);
  const p = pair ?? shown;

  const save = async () => {
    if (!pair) return;
    if (!symbol.trim()) {
      setErr('请填写品种名');
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      const saved = await api.patch<Pair>(`/api/market-pairs/${pair.id}`, { symbol: symbol.trim(), state, note });
      toast.success('已保存');
      onSaved(saved);
    } catch (e) {
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const legA = p ? pairLegA(p) : null;
  const legB = p ? pairLegB(p) : null;

  return (
    <Modal
      open={pair !== null}
      onClose={onClose}
      width={520}
      title="编辑匹配对"
      description="状态只是你的标记，不会自动改：黑名单 = 明确不做（如 Pre-IPO、两边定价源不同），暂缓 = 暂时不做。"
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" icon="check" loading={busy} onClick={() => void save()}>
            保存
          </Button>
        </>
      }
    >
      {p && legA && legB && (
        <div className="form-stack">
          <dl className="kv">
            <dt>
              腿 A · <VenueBadge venue={legA.exchange} compact />
            </dt>
            <dd>
              <code>{legA.symbol}</code>{' '}
              {marketSubLabel(legA, byId(legA.exchange)?.source_schema.scope_placeholder ?? '主市场') && (
                <span className="muted">{marketSubLabel(legA, byId(legA.exchange)?.source_schema.scope_placeholder ?? '主市场')} · </span>
              )}
              {fmtPrice(legA.mark_px)} <Badge tone={marketStatus(legA).tone}>{marketStatus(legA).label}</Badge>
            </dd>
            <dt>
              腿 B · <VenueBadge venue={legB.exchange} compact />
            </dt>
            <dd>
              <code>{legB.symbol}</code>{' '}
              {marketSubLabel(legB, byId(legB.exchange)?.source_schema.scope_placeholder ?? '主市场') && (
                <span className="muted">{marketSubLabel(legB, byId(legB.exchange)?.source_schema.scope_placeholder ?? '主市场')} · </span>
              )}
              {fmtPrice(legB.mark_px)} <Badge tone={marketStatus(legB).tone}>{marketStatus(legB).label}</Badge>
            </dd>
            <dt>上次校验</dt>
            <dd className="muted">{p.dev_at ? `${fmtBp(p.dev_bp)}（${p.dev_basis === 'mid' ? '实时中间价' : '同步标记价'}）· ${fmtTime(p.dev_at)}${p.dev_confirmed ? ' · 价差超阈值，已二次确认' : ''}` : '没有校验记录'}</dd>
          </dl>
          {p.health.reasons.length > 0 && (
            <div className={`callout ${p.health.level === 'bad' ? 'callout-bad' : 'callout-warn'}`} role="status">
              <ul className="reasons">
                {p.health.reasons.map((r) => (
                  <li key={r}>{r}</li>
                ))}
              </ul>
            </div>
          )}
          <Field label="品种名" required hint="只是显示用的名字，不影响匹配">
            <Input aria-label="品种名" value={symbol} onChange={setSymbol} />
          </Field>
          <Field label="状态">
            <Segmented<PairState>
              aria-label="状态"
              value={state}
              onChange={setState}
              options={(Object.keys(STATE_LABEL) as PairState[]).map((s) => ({ value: s, label: STATE_LABEL[s] }))}
            />
          </Field>
          <Field label="备注（可选）">
            <Input aria-label="备注" value={note} onChange={setNote} placeholder="例如：Pre-IPO，两边定价源不同" />
          </Field>
          {err && (
            <p className="form-err" role="alert">
              {err}
            </p>
          )}
        </div>
      )}
    </Modal>
  );
}
