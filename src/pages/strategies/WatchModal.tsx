import { useEffect, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { api, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { Modal } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Checkbox } from '../../ui/controls';
import { Badge, Empty } from '../../ui/misc';
import { STATE_LABEL } from '../markets/types';
import { SESSION_KIND_LABEL, type Pair, type SessionKind, type Strategy } from './types';

const defaultKind = (p: Pair): SessionKind => (p.hl.dex === '' ? '24x7' : 'nyse');

/** 选择模板观察哪些匹配对（只能选「市场目录」里已经确认的），并为每个对指定时段类型 */
export function WatchModal({ open, onClose, strategy, pairs, onSaved }: { open: boolean; onClose: () => void; strategy: Strategy; pairs: Pair[]; onSaved: () => Promise<void> | void }) {
  const [picked, setPicked] = useState<Map<number, SessionKind>>(new Map());
  const [busy, setBusy] = useState(false);

  // 只在“打开”时按当前观察对初始化勾选；页面定时刷新带来的新对象不能把正在勾选的内容重置
  const latest = useRef(strategy);
  latest.current = strategy;
  useEffect(() => {
    if (open) setPicked(new Map(latest.current.watch.map((w) => [w.market_pair_id, w.session_kind])));
  }, [open]);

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
      // 保持列表里的顺序（也是信号表里的顺序）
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
      description="观察 = 连上两边行情实时算信号，不下单。每个对要选交易时段规则：HIP-3 dex（美股永续）按美股时段，主 dex（币种）全天候。"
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
          description="先在「市场目录」里把 Hyperliquid 和 Lighter 的市场逐个确认匹配——这里不会按名字去猜。"
          actions={
            <Link to="/markets" onClick={onClose}>
              <Button variant="primary" icon="link">
                去市场目录
              </Button>
            </Link>
          }
        />
      ) : (
        <ul className="wm">
          {pairs.map((p) => {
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
                      {p.hl.symbol} ↔ {p.lt.symbol}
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
      )}
    </Modal>
  );
}
