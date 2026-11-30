import { Badge } from '../../ui/misc';
import { STRATEGY_KIND_LABEL, type Strategy } from './types';

function MonitorBadge({ s }: { s: Strategy }) {
  if (s.archived) return <Badge tone="neutral">已归档</Badge>;
  if (s.monitor?.state === 'running') return <Badge tone="good" dot>监控中</Badge>;
  if (s.monitor?.state === 'error') return <Badge tone="bad" dot>异常</Badge>;
  if (s.watch.length > 0) return <Badge tone="warn" dot>未运行</Badge>;
  return <Badge tone="neutral">未观察</Badge>;
}

/** 左侧的模板列表 */
export function StrategyList({ strategies, selectedId, onSelect }: { strategies: Strategy[]; selectedId: number | null; onSelect: (id: number) => void }) {
  const sorted = [...strategies].sort((a, b) => Number(a.archived) - Number(b.archived) || a.id - b.id);
  return (
    <ul className="sl" aria-label="策略模板">
      {sorted.map((s) => (
        <li key={s.id}>
          <button type="button" className={`sl-item${s.id === selectedId ? ' is-on' : ''}${s.archived ? ' is-archived' : ''}`} aria-current={s.id === selectedId ? 'true' : undefined} onClick={() => onSelect(s.id)}>
            <span className="sl-top">
              <span className="sl-name">{s.name}</span>
              <span className="muted sl-ver">v{s.version}</span>
            </span>
            <span className="sl-sub">
              <MonitorBadge s={s} />
              {s.kind && s.kind !== 'spread_arb' && <Badge tone="neutral">{STRATEGY_KIND_LABEL[s.kind] ?? s.kind}</Badge>}
              <span className="muted">{s.kind === 'directional' ? '单市场' : `${s.watch.length} 个匹配对`}</span>
            </span>
          </button>
        </li>
      ))}
    </ul>
  );
}
