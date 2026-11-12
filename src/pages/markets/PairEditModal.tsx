import { useEffect, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { fmtBp, fmtPrice, fmtTime } from '../../lib/format';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { toast } from '../../ui/Toast';
import { Input, Segmented } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import { STATE_LABEL, marketStatus, type Pair, type PairState } from './types';

/** 编辑一个匹配对：品种名、状态（启用 / 暂缓 / 黑名单）、备注。两边的市场本身不能改——要换请解除后重新匹配。 */
export function PairEditModal({ pair, onClose, onSaved }: { pair: Pair | null; onClose: () => void; onSaved: (p: Pair) => void }) {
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

  // 关闭动画期间 pair 已被置空：保留最后一个，避免内容闪没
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
      {p && (
        <div className="form-stack">
          <dl className="kv">
            <dt>Hyperliquid</dt>
            <dd>
              <code>{p.hl.symbol}</code> {p.hl_asset_id != null && <span className="muted">#{p.hl_asset_id}</span>} · {p.hl.dex || '主 dex'} · {fmtPrice(p.hl.mark_px)} <Badge tone={marketStatus(p.hl).tone}>{marketStatus(p.hl).label}</Badge>
            </dd>
            <dt>Lighter</dt>
            <dd>
              <code>{p.lt.symbol}</code> <span className="muted">#{p.lt.ext_id}</span> · {fmtPrice(p.lt.mark_px)} <Badge tone={marketStatus(p.lt).tone}>{marketStatus(p.lt).label}</Badge>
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
