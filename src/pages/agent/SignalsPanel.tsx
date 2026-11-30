import { useCallback, useEffect, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Input } from '../../ui/controls';
import { Badge, Empty } from '../../ui/misc';
import type { AgentSignal } from './types';

interface BotLite {
  id: number;
  name: string;
  mode: string;
}

export function SignalsPanel() {
  const [signals, setSignals] = useState<AgentSignal[]>([]);
  const [bots, setBots] = useState<BotLite[]>([]);
  const [botId, setBotId] = useState<string>('');
  const [symbol, setSymbol] = useState('BTC');
  const [bias, setBias] = useState<'long' | 'short' | 'flat'>('long');
  const [confidence, setConfidence] = useState('0.80');
  const [ttlMin, setTtlMin] = useState('15');
  const [rationale, setRationale] = useState('');
  const [submitting, setSubmitting] = useState(false);

  const load = useCallback(async () => {
    try {
      const [sigRes, botsRes] = await Promise.all([
        api.get<{ signals: AgentSignal[] }>('/api/agent/signals?limit=100'),
        api.get<BotLite[]>('/api/bots'),
      ]);
      const list = Array.isArray(botsRes) ? botsRes : [];
      setSignals(Array.isArray(sigRes?.signals) ? sigRes.signals : []);
      setBots(list);
      if (!botId && list.length > 0) {
        setBotId(String(list[0].id));
      }
    } catch (e) {
      toast.error({ title: '加载策略信号流失败', description: errorMessage(e) });
    }
  }, [botId]);

  useEffect(() => {
    void load();
  }, [load]);

  const handleInject = async () => {
    if (!botId || !symbol.trim()) {
      toast.warning({ title: '请填写目标 Bot 和标的符号' });
      return;
    }
    setSubmitting(true);
    try {
      await api.post(`/api/bots/${botId}/agent-signal`, {
        symbol: symbol.trim(),
        bias,
        confidence: Number(confidence) || 0.75,
        ttl_ms: Math.max(1, Number(ttlMin) || 15) * 60_000,
        max_notional_scale: 1.0,
        rationale: rationale.trim() || '人工 / Agent 面板注入',
      });
      toast.success({ title: '信号已注入并写入审计日志' });
      setRationale('');
      await load();
    } catch (e) {
      toast.error({ title: '信号注入失败', description: errorMessage(e) });
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="ag-stack">
      <div className="card ag-form-card">
        <div className="ag-card-title">手动 / 测试注入 `agent_signal` 信号</div>
        <div className="muted ag-card-hint">向运行中的 `agent_signal` 策略 Bot 注入慢周期方向信号；热路径仍由确定性 Rust 止盈/止损/风控把关。</div>
        <div className="ag-grid-4">
          <div className="field">
            <label>目标 Bot</label>
            <Select
              value={botId}
              onChange={setBotId}
              placeholder="选择 Bot"
              options={bots.map((b) => ({ value: String(b.id), label: `${b.name} (${b.mode === 'live' ? '实盘' : '纸面'})` }))}
            />
          </div>
          <div className="field">
            <label>标的符号</label>
            <Input value={symbol} onChange={setSymbol} placeholder="如 BTC / ETH / NVDA" />
          </div>
          <div className="field">
            <label>方向 Bias</label>
            <Select
              value={bias}
              onChange={(v) => setBias(v as 'long' | 'short' | 'flat')}
              options={[
                { value: 'long', label: '做多 (long)' },
                { value: 'short', label: '做空 (short)' },
                { value: 'flat', label: '平仓观望 (flat)' },
              ]}
            />
          </div>
          <div className="field">
            <label>置信度 (0–1) / 有效期 (分)</label>
            <div className="ag-inline-2">
              <Input value={confidence} onChange={setConfidence} placeholder="0.80" />
              <Input value={ttlMin} onChange={setTtlMin} placeholder="15" />
            </div>
          </div>
        </div>
        <div className="ag-inject-row">
          <Input value={rationale} onChange={setRationale} placeholder="研判理由（可选，写入审计日志）…" />
          <Button variant="primary" icon="zap" loading={submitting} disabled={!botId} onClick={() => void handleInject()}>
            注入信号
          </Button>
        </div>
      </div>

      <div className="ag-toolbar">
        <div className="ag-card-title">最近信号审计流</div>
        <Button size="sm" icon="refresh" onClick={() => void load()}>
          刷新
        </Button>
      </div>

      {signals.length === 0 ? (
        <Empty icon="activity" title="暂无 Agent 信号记录" description="当 Copilot、MCP 客户端或上方表单向 agent_signal Bot 注入信号时，这里会展示完整审计轨迹。" />
      ) : (
        <div className="card ag-table-wrap">
          <table className="ag-table">
            <thead>
              <tr>
                <th>时间</th>
                <th>Bot</th>
                <th>标的</th>
                <th>方向</th>
                <th>置信度</th>
                <th>有效期</th>
                <th>状态</th>
                <th>来源与理由</th>
              </tr>
            </thead>
            <tbody>
              {signals.map((s) => (
                <tr key={s.id}>
                  <td className="mono">{new Date(s.created_at).toLocaleString()}</td>
                  <td className="mono">#{s.bot_id}</td>
                  <td className="mono">{s.symbol}</td>
                  <td>
                    <Badge tone={s.bias === 'long' ? 'good' : s.bias === 'short' ? 'bad' : 'neutral'}>{s.bias}</Badge>
                  </td>
                  <td className="mono">{(s.confidence * 100).toFixed(0)}%</td>
                  <td className="mono">{Math.round(s.ttl_ms / 60000)}m</td>
                  <td>
                    {s.accepted ? <Badge tone="good">已送达</Badge> : <Badge tone="bad">{s.reject_reason || '被拒绝'}</Badge>}
                  </td>
                  <td>
                    <span className="muted mono">{s.source}</span>
                    {s.rationale ? ` · ${s.rationale}` : ''}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
