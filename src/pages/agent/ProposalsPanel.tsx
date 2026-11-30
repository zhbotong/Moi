import { useCallback, useEffect, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Badge, Empty, type BadgeTone } from '../../ui/misc';
import type { AgentProposal } from './types';

const STATUS_META: Record<string, { label: string; tone: BadgeTone }> = {
  pending: { label: '待审批', tone: 'accent' },
  executed: { label: '已批准执行', tone: 'good' },
  rejected: { label: '已拒绝', tone: 'neutral' },
  expired: { label: '已过期', tone: 'neutral' },
  failed: { label: '执行失败', tone: 'bad' },
};

export function ProposalsPanel({ onCountChange }: { onCountChange?: (pending: number) => void }) {
  const [items, setItems] = useState<AgentProposal[]>([]);
  const [busyId, setBusyId] = useState<number | null>(null);

  const load = useCallback(async () => {
    try {
      const res = await api.get<{ proposals: AgentProposal[]; pending_count: number }>('/api/agent/proposals?limit=100');
      setItems(res.proposals);
      onCountChange?.(res.pending_count);
    } catch (e) {
      toast.error({ title: '加载提案列表失败', description: errorMessage(e) });
    }
  }, [onCountChange]);

  useEffect(() => {
    void load();
  }, [load]);

  const handleApprove = async (p: AgentProposal) => {
    const ok = await confirm({
      title: `批准并执行提案 #${p.id}？`,
      description: `动作：${p.target_summary}\n理由：${p.rationale}\n\n批准后将立即生效并写入审计日志。`,
      confirmText: '批准执行',
      danger: p.action_kind.startsWith('kill_') || p.action_kind === 'apply_strategy_params',
    });
    if (!ok) return;
    setBusyId(p.id);
    try {
      await api.post(`/api/agent/proposals/${p.id}/approve`);
      toast.success({ title: `提案 #${p.id} 已批准执行` });
      await load();
    } catch (e) {
      toast.error({ title: '提案执行失败', description: errorMessage(e) });
      await load();
    } finally {
      setBusyId(null);
    }
  };

  const handleReject = async (p: AgentProposal) => {
    setBusyId(p.id);
    try {
      await api.post(`/api/agent/proposals/${p.id}/reject`);
      toast.info({ title: `已拒绝提案 #${p.id}` });
      await load();
    } catch (e) {
      toast.error({ title: '拒绝失败', description: errorMessage(e) });
    } finally {
      setBusyId(null);
    }
  };

  return (
    <div className="ag-stack">
      <div className="ag-toolbar">
        <div className="muted">所有涉及实盘 Bot、策略参数应用或全局风控的 Agent 操作均进入此处，需人工核对后生效。</div>
        <Button size="sm" icon="refresh" onClick={() => void load()}>
          刷新
        </Button>
      </div>

      {items.length === 0 ? (
        <Empty icon="shield" title="暂无审批提案" description="当 Copilot、外部 MCP 客户端或定时巡检提出 L2 变更建议时，会出现在这里。" />
      ) : (
        <div className="ag-prop-list">
          {items.map((p) => {
            const st = STATUS_META[p.status] ?? { label: p.status, tone: 'neutral' as const };
            return (
              <div key={p.id} className="card ag-prop-card">
                <div className="ag-prop-hd">
                  <div className="ag-prop-title">
                    <Badge tone={st.tone}>{st.label}</Badge>
                    <span className="mono">#{p.id}</span>
                    <strong>{p.target_summary}</strong>
                    <span className="muted mono">({p.action_kind})</span>
                  </div>
                  <div className="muted">
                    来源：{p.source} · {new Date(p.created_at).toLocaleString()}
                  </div>
                </div>
                <div className="ag-prop-rationale">
                  <span className="muted">提案理由：</span>
                  {p.rationale}
                </div>
                <pre className="ag-code mono">{p.preview_json && p.preview_json !== '{}' ? p.preview_json : p.payload_json}</pre>
                {p.result_json && <pre className="ag-code ag-code-result mono">执行结果：{p.result_json}</pre>}
                <div className="ag-prop-ft">
                  <span className="muted">
                    {p.reviewed_by ? `审批人：${p.reviewed_by} · ${p.reviewed_at ? new Date(p.reviewed_at).toLocaleString() : ''}` : `有效期至：${new Date(p.expires_at).toLocaleString()}`}
                  </span>
                  {p.status === 'pending' && (
                    <div className="ag-actions">
                      <Button size="sm" variant="ghost" loading={busyId === p.id} onClick={() => void handleReject(p)}>
                        拒绝
                      </Button>
                      <Button size="sm" variant="primary" loading={busyId === p.id} onClick={() => void handleApprove(p)}>
                        批准并执行
                      </Button>
                    </div>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
