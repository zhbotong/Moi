import { useCallback, useEffect, useRef, useState } from 'react';
import { Icon } from '../../icons';
import { api, errorMessage } from '../../lib/api';
import { Button, IconButton } from '../../ui/Button';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Badge, Empty } from '../../ui/misc';
import type { AgentMessage, AgentProvider, AgentSession, ToolCallItem } from './types';

const QUICK_PROMPTS = [
  { label: '系统健康体检', text: '请先查系统总览和所有 Bot 状态，帮我做一次完整的健康体检并指出需要关注的异常。' },
  { label: '诊断为何无成交', text: '请检查运行中的 Bot 快照与执行诊断事件，分析为什么没有成交或存在拒单/零成交。' },
  { label: '归因最近告警', text: '请拉取最近的 P0/P1 告警和风控状态，归纳根因并给出处置建议；需要实盘操作请提交 L2 提案。' },
  { label: '复盘回测与参数', text: '请列出最近的回测报告和当前策略模板参数，对比分析是否存在明显可优化项。' },
];

interface CopilotChatProps {
  compact?: boolean;
  pageContext?: string;
  onProposalHint?: () => void;
}

export function CopilotChat({ compact = false, pageContext, onProposalHint }: CopilotChatProps) {
  const [providers, setProviders] = useState<AgentProvider[]>([]);
  const [providerId, setProviderId] = useState<string>('');
  const [sessions, setSessions] = useState<AgentSession[]>([]);
  const [activeId, setActiveId] = useState<number | null>(null);
  const [activeSession, setActiveSession] = useState<AgentSession | null>(null);
  const [messages, setMessages] = useState<AgentMessage[]>([]);
  const [input, setInput] = useState('');
  const [sending, setSending] = useState(false);
  const [expandedTools, setExpandedTools] = useState<Record<number, boolean>>({});
  const scrollRef = useRef<HTMLDivElement>(null);

  const loadMeta = useCallback(async () => {
    try {
      const [pRes, sRes] = await Promise.all([
        api.get<{ providers: AgentProvider[] }>('/api/agent/providers'),
        api.get<{ sessions: AgentSession[] }>('/api/agent/sessions'),
      ]);
      setProviders(pRes.providers);
      if (!providerId && pRes.providers.length > 0) {
        const def = pRes.providers.find((p) => p.enabled && p.is_default) ?? pRes.providers.find((p) => p.enabled);
        if (def) setProviderId(String(def.id));
      }
      setSessions(sRes.sessions);
      if (activeId == null && sRes.sessions.length > 0) {
        setActiveId(sRes.sessions[0].id);
      }
    } catch (e) {
      toast.error({ title: '加载 Agent 会话失败', description: errorMessage(e) });
    }
  }, [activeId, providerId]);

  const loadSession = useCallback(async (id: number) => {
    try {
      const res = await api.get<{ session: AgentSession; messages: AgentMessage[] }>(`/api/agent/sessions/${id}`);
      setActiveSession(res.session);
      setMessages(res.messages);
      if (res.session.status === 'idle' && onProposalHint) {
        onProposalHint();
      }
    } catch (e) {
      toast.error({ title: '读取会话失败', description: errorMessage(e) });
    }
  }, [onProposalHint]);

  useEffect(() => {
    void loadMeta();
  }, [loadMeta]);

  useEffect(() => {
    if (activeId != null) void loadSession(activeId);
    else {
      setActiveSession(null);
      setMessages([]);
    }
  }, [activeId, loadSession]);

  // 会话处于 running 状态时每秒轮询一次（符合 Moi 无 WS/SSE 的设计）
  useEffect(() => {
    if (activeId == null || activeSession?.status !== 'running') return;
    const timer = window.setInterval(() => {
      if (!document.hidden) void loadSession(activeId);
    }, 1000);
    return () => window.clearInterval(timer);
  }, [activeId, activeSession?.status, loadSession]);

  useEffect(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [messages.length]);

  const createNewSession = async (title?: string): Promise<number | null> => {
    try {
      const res = await api.post<{ session: AgentSession }>('/api/agent/sessions', {
        title: title ?? '',
        provider_id: providerId ? Number(providerId) : null,
      });
      setSessions((prev) => [res.session, ...prev]);
      setActiveId(res.session.id);
      setActiveSession(res.session);
      setMessages([]);
      return res.session.id;
    } catch (e) {
      toast.error({ title: '新建会话失败', description: errorMessage(e) });
      return null;
    }
  };

  const deleteSession = async (id: number) => {
    try {
      await api.delete(`/api/agent/sessions/${id}`);
      setSessions((prev) => {
        const next = prev.filter((s) => s.id !== id);
        if (activeId === id) setActiveId(next[0]?.id ?? null);
        return next;
      });
    } catch (e) {
      toast.error({ title: '删除会话失败', description: errorMessage(e) });
    }
  };

  const sendText = async (raw: string) => {
    const text = raw.trim();
    if (!text || sending || activeSession?.status === 'running') return;
    setSending(true);
    try {
      let sid = activeId;
      if (sid == null) {
        sid = await createNewSession(text.slice(0, 24));
        if (sid == null) return;
      }
      await api.post(`/api/agent/sessions/${sid}/messages`, {
        content: text,
        provider_id: providerId ? Number(providerId) : null,
        page_context: pageContext,
      });
      setInput('');
      await loadSession(sid);
    } catch (e) {
      toast.error({ title: '发送失败', description: errorMessage(e) });
    } finally {
      setSending(false);
    }
  };

  const enabledProviders = providers.filter((p) => p.enabled);

  return (
    <div className={compact ? 'ag-chat ag-chat-compact' : 'ag-chat'}>
      {!compact && (
        <aside className="ag-sess-list">
          <div className="ag-sess-hd">
            <span className="ag-sess-title">会话历史</span>
            <Button size="sm" variant="primary" icon="plus" onClick={() => void createNewSession()}>
              新对话
            </Button>
          </div>
          <div className="ag-sess-items">
            {sessions.length === 0 ? (
              <div className="muted ag-sess-empty">暂无历史会话</div>
            ) : (
              sessions.map((s) => (
                <div
                  key={s.id}
                  role="button"
                  tabIndex={0}
                  className={`ag-sess-item${s.id === activeId ? ' is-active' : ''}`}
                  onClick={() => setActiveId(s.id)}
                  onKeyDown={(e) => e.key === 'Enter' && setActiveId(s.id)}
                >
                  <div className="ag-sess-row">
                    <span className="ag-sess-name">{s.title}</span>
                    {s.source === 'patrol' && <Badge tone="neutral">巡检</Badge>}
                  </div>
                  <div className="ag-sess-meta">
                    <span className="muted">{s.status === 'running' ? '思考中…' : new Date(s.updated_at).toLocaleString()}</span>
                    <IconButton
                      icon="trash"
                      size="sm"
                      label="删除会话"
                      onClick={(e) => {
                        e.stopPropagation();
                        void deleteSession(s.id);
                      }}
                    />
                  </div>
                </div>
              ))
            )}
          </div>
        </aside>
      )}

      <div className="ag-chat-main">
        <div className="ag-chat-bar">
          <div className="ag-chat-bar-left">
            <Select
              size="sm"
              prefix="模型"
              value={providerId}
              onChange={setProviderId}
              placeholder="请先配置模型"
              options={enabledProviders.map((p) => ({ value: String(p.id), label: `${p.name} (${p.model})` }))}
            />
            {compact && (
              <Button size="sm" variant="ghost" icon="plus" onClick={() => void createNewSession()}>
                新对话
              </Button>
            )}
          </div>
          {activeSession?.status === 'running' && (
            <Badge tone="accent">Agent 正在调用工具分析…</Badge>
          )}
          {activeSession?.status === 'error' && activeSession.last_error && (
            <Badge tone="bad">上次执行出错</Badge>
          )}
        </div>

        <div className="ag-msg-list" ref={scrollRef}>
          {messages.length === 0 ? (
            <Empty
              icon="sparkles"
              title="Moi 智能运维与投研 Copilot"
              description={
                enabledProviders.length === 0
                  ? '尚未配置大模型，请先前往「Agent 中心 → 模型与 MCP」添加模型（支持 OpenAI / Anthropic / Gemini / 本地 Ollama）。'
                  : '可直接查询盘面、诊断 Bot 异常/无成交原因、分析执行日志或提出参数调优提案（实盘操作均需人工审批）。'
              }
            />
          ) : (
            messages.map((m) => {
              if (m.role === 'tool') {
                const open = !!expandedTools[m.id];
                return (
                  <div key={m.id} className="ag-tool-card">
                    <button
                      type="button"
                      className="ag-tool-head"
                      onClick={() => setExpandedTools((prev) => ({ ...prev, [m.id]: !open }))}
                    >
                      <Icon name="zap" size={13} />
                      <span className="mono">工具返回：{m.tool_name || 'tool'}</span>
                      <Icon name={open ? 'chevronUp' : 'chevronDown'} size={13} />
                    </button>
                    {open && <pre className="ag-tool-body mono">{m.content}</pre>}
                  </div>
                );
              }
              let toolCalls: ToolCallItem[] = [];
              if (m.tool_calls_json) {
                try {
                  toolCalls = JSON.parse(m.tool_calls_json);
                } catch {
                  toolCalls = [];
                }
              }
              return (
                <div key={m.id} className={`ag-msg ag-msg-${m.role}`}>
                  <div className="ag-msg-role">{m.role === 'user' ? '我' : 'Moi Agent'}</div>
                  {m.content && <div className="ag-msg-content">{m.content}</div>}
                  {toolCalls.length > 0 && (
                    <div className="ag-tc-list">
                      {toolCalls.map((tc) => (
                        <div key={tc.id} className="ag-tc-chip mono">
                          <Icon name="workflow" size={12} />
                          <span>调用 {tc.name}</span>
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              );
            })
          )}
          {activeSession?.status === 'error' && activeSession.last_error && (
            <div className="callout callout-danger">{activeSession.last_error}</div>
          )}
        </div>

        <div className="ag-quick-row">
          {QUICK_PROMPTS.map((q) => (
            <button
              key={q.label}
              type="button"
              className="ag-quick-chip"
              disabled={sending || activeSession?.status === 'running' || enabledProviders.length === 0}
              onClick={() => void sendText(q.text)}
            >
              {q.label}
            </button>
          ))}
        </div>

        <div className="ag-composer">
          <textarea
            className="ag-textarea"
            rows={compact ? 2 : 3}
            placeholder={enabledProviders.length === 0 ? '请先在「模型与 MCP」配置模型…' : '输入指令或问题（Enter 发送，Shift+Enter 换行）…'}
            value={input}
            disabled={sending || activeSession?.status === 'running' || enabledProviders.length === 0}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && !e.shiftKey) {
                e.preventDefault();
                void sendText(input);
              }
            }}
          />
          <Button
            variant="primary"
            icon="sparkles"
            loading={sending || activeSession?.status === 'running'}
            disabled={!input.trim() || enabledProviders.length === 0}
            onClick={() => void sendText(input)}
          >
            发送
          </Button>
        </div>
      </div>
    </div>
  );
}
