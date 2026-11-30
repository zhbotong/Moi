import { useCallback, useEffect, useRef, useState } from 'react';
import { Icon, type IconName } from '../../icons';
import { api, errorMessage } from '../../lib/api';
import { Button, IconButton } from '../../ui/Button';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Badge } from '../../ui/misc';
import type { AgentMessage, AgentProvider, AgentSession, ToolCallItem } from './types';

const QUICK_PROMPTS: Array<{ icon: IconName; label: string; desc: string; text: string }> = [
  {
    icon: 'activity',
    label: '系统健康体检',
    desc: '检查全部 Bot 运行态、风控限额与行情连接',
    text: '请先查系统总览和所有 Bot 状态，帮我做一次完整的健康体检并指出需要关注的异常。',
  },
  {
    icon: 'search',
    label: '诊断为何无成交',
    desc: '聚合执行日志，排查零成交、拒单与盘口门控',
    text: '请检查运行中的 Bot 快照与执行诊断事件，分析为什么没有成交或存在拒单/零成交。',
  },
  {
    icon: 'alert',
    label: '归因最近告警',
    desc: '汇总 P0/P1 告警并给出处置建议或 L2 提案',
    text: '请拉取最近的 P0/P1 告警和风控状态，归纳根因并给出处置建议；需要实盘操作请提交 L2 提案。',
  },
  {
    icon: 'barChart',
    label: '复盘回测与参数',
    desc: '对比最近回测指标与当前策略模板参数',
    text: '请列出最近的回测报告和当前策略模板参数，对比分析是否存在明显可优化项。',
  },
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
      const pList = Array.isArray(pRes?.providers) ? pRes.providers : [];
      const sList = Array.isArray(sRes?.sessions) ? sRes.sessions : [];
      setProviders(pList);
      if (!providerId && pList.length > 0) {
        const def = pList.find((p) => p.enabled && p.is_default) ?? pList.find((p) => p.enabled);
        if (def) setProviderId(String(def.id));
      }
      setSessions(sList);
      if (activeId == null && sList.length > 0) {
        setActiveId(sList[0].id);
      }
    } catch (e) {
      toast.error({ title: '加载 Agent 会话失败', description: errorMessage(e) });
    }
  }, [activeId, providerId]);

  const loadSession = useCallback(
    async (id: number) => {
      try {
        const res = await api.get<{ session: AgentSession; messages: AgentMessage[] }>(`/api/agent/sessions/${id}`);
        setActiveSession(res.session);
        setMessages(Array.isArray(res?.messages) ? res.messages : []);
        if (res.session.status === 'idle' && onProposalHint) {
          onProposalHint();
        }
      } catch (e) {
        toast.error({ title: '读取会话失败', description: errorMessage(e) });
      }
    },
    [onProposalHint],
  );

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
  const busy = sending || activeSession?.status === 'running';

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
              <div className="ag-sess-empty">
                <Icon name="sparkles" size={18} />
                <span>暂无历史会话</span>
              </div>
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
                    {s.source === 'patrol' && <Badge tone="info">巡检</Badge>}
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
          <div className="ag-chat-bar-right">
            {activeSession?.status === 'running' && (
              <Badge tone="accent" dot>
                Agent 正在调用工具分析…
              </Badge>
            )}
            {activeSession?.status === 'error' && activeSession.last_error && (
              <Badge tone="bad" dot>
                上次执行出错
              </Badge>
            )}
          </div>
        </div>

        <div className="ag-msg-list" ref={scrollRef}>
          {messages.length === 0 ? (
            <div className="ag-welcome">
              <div className="ag-welcome-icon">
                <Icon name="sparkles" size={22} />
              </div>
              <h2 className="ag-welcome-title">Moi 智能运维与投研 Copilot</h2>
              <p className="ag-welcome-desc">
                {enabledProviders.length === 0
                  ? '尚未配置大模型，请先前往「模型与 MCP」添加 Provider（支持 OpenAI / Anthropic / Gemini / 本地 Ollama）。'
                  : '直接查询盘面、诊断 Bot 异常与无成交原因、分析执行日志或生成参数调优提案（所有实盘操作均需人工审批）。'}
              </p>
              <div className={compact ? 'ag-prompt-grid ag-prompt-grid-1' : 'ag-prompt-grid'}>
                {QUICK_PROMPTS.map((q) => (
                  <button
                    key={q.label}
                    type="button"
                    className="ag-prompt-card"
                    disabled={busy || enabledProviders.length === 0}
                    onClick={() => void sendText(q.text)}
                  >
                    <span className="ag-prompt-ic">
                      <Icon name={q.icon} size={15} />
                    </span>
                    <span className="ag-prompt-body">
                      <span className="ag-prompt-label">{q.label}</span>
                      <span className="ag-prompt-desc">{q.desc}</span>
                    </span>
                  </button>
                ))}
              </div>
            </div>
          ) : (
            <div className="ag-stream">
              {messages.map((m) => {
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
                        <span className="mono">工具返回 · {m.tool_name || 'tool'}</span>
                        <span className="ag-tool-spacer" />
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
                    <div className="ag-msg-head">
                      <span className="ag-msg-role">{m.role === 'user' ? '我' : 'Moi Agent'}</span>
                      <span className="ag-msg-time mono">{new Date(m.created_at).toLocaleTimeString()}</span>
                    </div>
                    {m.content && <div className="ag-msg-content">{m.content}</div>}
                    {toolCalls.length > 0 && (
                      <div className="ag-tc-list">
                        {toolCalls.map((tc) => (
                          <span key={tc.id} className="ag-tc-chip mono">
                            <Icon name="workflow" size={12} />
                            <span>{tc.name}</span>
                          </span>
                        ))}
                      </div>
                    )}
                  </div>
                );
              })}
              {activeSession?.status === 'error' && activeSession.last_error && (
                <div className="callout callout-danger">{activeSession.last_error}</div>
              )}
            </div>
          )}
        </div>

        <div className="ag-composer-wrap">
          <div className="ag-composer-box">
            <textarea
              className="ag-textarea"
              rows={compact ? 2 : 3}
              placeholder={enabledProviders.length === 0 ? '请先在「模型与 MCP」配置模型…' : '输入指令或问题，例如：分析当前运行中的 Bot 为什么没有成交…'}
              value={input}
              disabled={busy || enabledProviders.length === 0}
              onChange={(e) => setInput(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !e.shiftKey) {
                  e.preventDefault();
                  void sendText(input);
                }
              }}
            />
            <div className="ag-composer-ft">
              <span className="ag-composer-hint">Enter 发送 · Shift+Enter 换行</span>
              <Button
                size="sm"
                variant="primary"
                icon="sparkles"
                loading={busy}
                disabled={!input.trim() || enabledProviders.length === 0}
                onClick={() => void sendText(input)}
              >
                发送
              </Button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
