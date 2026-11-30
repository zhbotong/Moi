import { useCallback, useEffect, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { Modal } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Input, Switch } from '../../ui/controls';
import { Badge, Empty } from '../../ui/misc';
import type { AgentProvider, AgentToken } from './types';

const PRESETS: Record<string, { protocol: 'openai' | 'anthropic' | 'gemini'; base_url: string; model: string }> = {
  openai: { protocol: 'openai', base_url: 'https://api.openai.com/v1', model: 'gpt-4o' },
  anthropic: { protocol: 'anthropic', base_url: 'https://api.anthropic.com/v1', model: 'claude-3-5-sonnet-20241022' },
  gemini: { protocol: 'gemini', base_url: 'https://generativelanguage.googleapis.com/v1beta', model: 'gemini-2.5-flash' },
  ollama: { protocol: 'openai', base_url: 'http://127.0.0.1:11434/v1', model: 'qwen2.5:14b' },
};

export function SettingsPanel() {
  const [providers, setProviders] = useState<AgentProvider[]>([]);
  const [tokens, setTokens] = useState<AgentToken[]>([]);
  const [testingId, setTestingId] = useState<number | null>(null);

  // Provider 弹窗表单
  const [modalOpen, setModalOpen] = useState(false);
  const [editId, setEditId] = useState<number | null>(null);
  const [pName, setPName] = useState('');
  const [pProtocol, setPProtocol] = useState<'openai' | 'anthropic' | 'gemini'>('openai');
  const [pBaseUrl, setPBaseUrl] = useState('https://api.openai.com/v1');
  const [pModel, setPModel] = useState('gpt-4o');
  const [pApiKey, setPApiKey] = useState('');
  const [pDefault, setPDefault] = useState(true);
  const [pEnabled, setPEnabled] = useState(true);
  const [saving, setSaving] = useState(false);

  // Token 弹窗表单
  const [tokName, setTokName] = useState('');
  const [tokScope, setTokScope] = useState<'readonly' | 'paper_ops'>('readonly');
  const [newSecret, setNewSecret] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const [pRes, tRes] = await Promise.all([
        api.get<{ providers: AgentProvider[] }>('/api/agent/providers'),
        api.get<{ tokens: AgentToken[] }>('/api/agent/tokens'),
      ]);
      setProviders(pRes.providers);
      setTokens(tRes.tokens);
    } catch (e) {
      toast.error({ title: '加载配置失败', description: errorMessage(e) });
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const openCreate = () => {
    setEditId(null);
    setPName('');
    setPProtocol('openai');
    setPBaseUrl(PRESETS.openai.base_url);
    setPModel(PRESETS.openai.model);
    setPApiKey('');
    setPDefault(providers.length === 0);
    setPEnabled(true);
    setModalOpen(true);
  };

  const openEdit = (p: AgentProvider) => {
    setEditId(p.id);
    setPName(p.name);
    setPProtocol(p.protocol);
    setPBaseUrl(p.base_url);
    setPModel(p.model);
    setPApiKey('');
    setPDefault(p.is_default);
    setPEnabled(p.enabled);
    setModalOpen(true);
  };

  const applyPreset = (key: string) => {
    const pr = PRESETS[key];
    if (!pr) return;
    setPProtocol(pr.protocol);
    setPBaseUrl(pr.base_url);
    setPModel(pr.model);
  };

  const saveProvider = async () => {
    setSaving(true);
    try {
      if (editId == null) {
        await api.post('/api/agent/providers', {
          name: pName,
          protocol: pProtocol,
          base_url: pBaseUrl,
          model: pModel,
          api_key: pApiKey,
          is_default: pDefault,
          enabled: pEnabled,
        });
        toast.success({ title: '模型 Provider 已添加' });
      } else {
        const body: Record<string, unknown> = {
          name: pName,
          protocol: pProtocol,
          base_url: pBaseUrl,
          model: pModel,
          is_default: pDefault,
          enabled: pEnabled,
        };
        if (pApiKey.trim()) body.api_key = pApiKey;
        await api.patch(`/api/agent/providers/${editId}`, body);
        toast.success({ title: '模型 Provider 已更新' });
      }
      setModalOpen(false);
      await load();
    } catch (e) {
      toast.error({ title: '保存失败', description: errorMessage(e) });
    } finally {
      setSaving(false);
    }
  };

  const deleteProvider = async (p: AgentProvider) => {
    const ok = await confirm({ title: `删除模型「${p.name}」？`, description: '删除后不可恢复，已有会话仍保留历史记录。', confirmText: '删除', danger: true });
    if (!ok) return;
    try {
      await api.delete(`/api/agent/providers/${p.id}`);
      toast.success({ title: '已删除' });
      await load();
    } catch (e) {
      toast.error({ title: '删除失败', description: errorMessage(e) });
    }
  };

  const testProvider = async (p: AgentProvider) => {
    setTestingId(p.id);
    try {
      const res = await api.post<{ ok: boolean; latency_ms: number; reply?: string; error?: string }>(`/api/agent/providers/${p.id}/test`);
      if (res.ok) {
        toast.success({ title: `连接成功（${res.latency_ms}ms）`, description: res.reply || 'OK' });
      } else {
        toast.error({ title: '连接失败', description: res.error || '未知错误' });
      }
    } catch (e) {
      toast.error({ title: '测试失败', description: errorMessage(e) });
    } finally {
      setTestingId(null);
    }
  };

  const createToken = async () => {
    if (!tokName.trim()) {
      toast.warning({ title: '请填写令牌名称' });
      return;
    }
    try {
      const res = await api.post<{ token: AgentToken; secret: string }>('/api/agent/tokens', { name: tokName.trim(), scope: tokScope });
      setNewSecret(res.secret);
      setTokName('');
      await load();
      toast.success({ title: 'MCP 令牌已生成（仅展示一次，请妥善保存）' });
    } catch (e) {
      toast.error({ title: '生成令牌失败', description: errorMessage(e) });
    }
  };

  const revokeToken = async (t: AgentToken) => {
    const ok = await confirm({ title: `撤销 MCP 令牌「${t.name}」？`, description: '撤销后使用该令牌的外部 Agent 将立刻失去访问权限。', confirmText: '撤销', danger: true });
    if (!ok) return;
    try {
      await api.post(`/api/agent/tokens/${t.id}/revoke`);
      toast.success({ title: '令牌已撤销' });
      await load();
    } catch (e) {
      toast.error({ title: '撤销失败', description: errorMessage(e) });
    }
  };

  const copyText = async (txt: string, label: string) => {
    try {
      await navigator.clipboard.writeText(txt);
      toast.success({ title: `已复制 ${label}` });
    } catch {
      toast.error({ title: '复制失败，请手动选中复制' });
    }
  };

  const mcpHttpConfig = JSON.stringify(
    {
      mcpServers: {
        moi: {
          url: `${window.location.origin}/api/mcp`,
          headers: { Authorization: `Bearer ${newSecret || '<替换为刚生成的 MCP 令牌>'}` },
        },
      },
    },
    null,
    2,
  );

  return (
    <div className="ag-stack">
      {/* 模型 Provider */}
      <div className="card ag-form-card">
        <div className="ag-toolbar">
          <div>
            <div className="ag-card-title">模型 Provider（程序内加密存储）</div>
            <div className="muted ag-card-hint">
              支持 OpenAI 兼容协议（OpenAI / DeepSeek / Ollama / vLLM）、Anthropic 与 Gemini。API Key 通过密钥库加密存入 SQLite，不依赖环境变量；本地免密模型可留空。
            </div>
          </div>
          <Button variant="primary" icon="plus" onClick={openCreate}>
            添加模型
          </Button>
        </div>

        {providers.length === 0 ? (
          <Empty icon="sparkles" title="尚未配置大模型" description="点击右上角「添加模型」配置 OpenAI / Anthropic / Gemini 或本地 Ollama。" />
        ) : (
          <div className="ag-table-wrap">
            <table className="ag-table">
              <thead>
                <tr>
                  <th>名称</th>
                  <th>协议</th>
                  <th>模型</th>
                  <th>接口地址</th>
                  <th>API Key</th>
                  <th>状态</th>
                  <th>操作</th>
                </tr>
              </thead>
              <tbody>
                {providers.map((p) => (
                  <tr key={p.id}>
                    <td>
                      <strong>{p.name}</strong> {p.is_default && <Badge tone="accent">默认</Badge>}
                    </td>
                    <td className="mono">{p.protocol}</td>
                    <td className="mono">{p.model}</td>
                    <td className="mono muted">{p.base_url}</td>
                    <td className="mono">{p.has_api_key ? p.api_key_hint : <span className="muted">免密</span>}</td>
                    <td>{p.enabled ? <Badge tone="good">启用</Badge> : <Badge tone="neutral">停用</Badge>}</td>
                    <td>
                      <div className="ag-actions">
                        <Button size="sm" loading={testingId === p.id} onClick={() => void testProvider(p)}>
                          测试连接
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => openEdit(p)}>
                          编辑
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => void deleteProvider(p)}>
                          删除
                        </Button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>

      {/* MCP 令牌与接入配置 */}
      <div className="card ag-form-card">
        <div className="ag-card-title">外部 MCP Server 接入令牌</div>
        <div className="muted ag-card-hint">
          外部 Agent 客户端（如 Antigravity / Claude）可通过 HTTP `POST /api/mcp`（Bearer 令牌）或本机 `moid mcp-stdio config/moi.toml` 接入。令牌永无权解锁密钥库或武装实盘。
        </div>

        <div className="ag-token-form">
          <Input value={tokName} onChange={setTokName} placeholder="令牌名称（如：本机 Claude / 投研脚本）" />
          <Select
            value={tokScope}
            onChange={(v) => setTokScope(v as 'readonly' | 'paper_ops')}
            options={[
              { value: 'readonly', label: 'readonly（仅 L0 只读 + L2 提案）' },
              { value: 'paper_ops', label: 'paper_ops（含 L1 纸面控制 + L2 提案）' },
            ]}
          />
          <Button variant="primary" icon="key" onClick={() => void createToken()}>
            生成令牌
          </Button>
        </div>

        {newSecret && (
          <div className="callout callout-info ag-secret-box">
            <div>
              <strong>新令牌（仅此一次展示）：</strong>
              <code className="mono">{newSecret}</code>
            </div>
            <Button size="sm" icon="copy" onClick={() => void copyText(newSecret, 'MCP 令牌')}>
              复制令牌
            </Button>
          </div>
        )}

        {tokens.length > 0 && (
          <div className="ag-table-wrap">
            <table className="ag-table">
              <thead>
                <tr>
                  <th>名称</th>
                  <th>提示</th>
                  <th>作用域</th>
                  <th>最近使用</th>
                  <th>状态</th>
                  <th>操作</th>
                </tr>
              </thead>
              <tbody>
                {tokens.map((t) => (
                  <tr key={t.id}>
                    <td>{t.name}</td>
                    <td className="mono">{t.token_hint}</td>
                    <td className="mono">{t.scope}</td>
                    <td className="mono muted">{t.last_used_at ? new Date(t.last_used_at).toLocaleString() : '未使用'}</td>
                    <td>{t.revoked_at ? <Badge tone="neutral">已撤销</Badge> : <Badge tone="good">有效</Badge>}</td>
                    <td>
                      {!t.revoked_at && (
                        <Button size="sm" variant="ghost" onClick={() => void revokeToken(t)}>
                          撤销
                        </Button>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}

        <div className="ag-mcp-snippet">
          <div className="ag-toolbar">
            <span className="muted">MCP 客户端配置示例（JSON）</span>
            <Button size="sm" icon="copy" onClick={() => void copyText(mcpHttpConfig, 'MCP 配置 JSON')}>
              复制配置
            </Button>
          </div>
          <pre className="ag-code mono">{mcpHttpConfig}</pre>
        </div>
      </div>

      <Modal
        open={modalOpen}
        onClose={() => setModalOpen(false)}
        title={editId == null ? '添加模型 Provider' : '编辑模型 Provider'}
        width={520}
        footer={
          <div className="ag-actions">
            <Button variant="ghost" onClick={() => setModalOpen(false)}>
              取消
            </Button>
            <Button variant="primary" loading={saving} onClick={() => void saveProvider()}>
              保存
            </Button>
          </div>
        }
      >
        <div className="ag-modal-form">
          <div className="ag-quick-row">
            <button type="button" className="ag-quick-chip" onClick={() => applyPreset('openai')}>
              OpenAI 预设
            </button>
            <button type="button" className="ag-quick-chip" onClick={() => applyPreset('anthropic')}>
              Anthropic 预设
            </button>
            <button type="button" className="ag-quick-chip" onClick={() => applyPreset('gemini')}>
              Gemini 预设
            </button>
            <button type="button" className="ag-quick-chip" onClick={() => applyPreset('ollama')}>
              本地 Ollama 预设
            </button>
          </div>
          <div className="field">
            <label>显示名称</label>
            <Input value={pName} onChange={setPName} placeholder="如：主力模型 / 本地 Qwen" />
          </div>
          <div className="field">
            <label>协议</label>
            <Select
              value={pProtocol}
              onChange={(v) => setPProtocol(v as 'openai' | 'anthropic' | 'gemini')}
              options={[
                { value: 'openai', label: 'OpenAI 兼容（OpenAI / DeepSeek / Ollama / vLLM）' },
                { value: 'anthropic', label: 'Anthropic Messages' },
                { value: 'gemini', label: 'Google Gemini' },
              ]}
            />
          </div>
          <div className="field">
            <label>Base URL</label>
            <Input value={pBaseUrl} onChange={setPBaseUrl} placeholder="https://api.openai.com/v1" />
          </div>
          <div className="field">
            <label>模型名称（Model ID）</label>
            <Input value={pModel} onChange={setPModel} placeholder="gpt-4o / claude-3-5-sonnet-20241022 / qwen2.5:14b" />
          </div>
          <div className="field">
            <label>{editId == null ? 'API Key（本地免密模型可留空；有密钥需先解锁密钥库）' : '替换 API Key（留空保持原密钥不变）'}</label>
            <Input secret mono value={pApiKey} onChange={setPApiKey} placeholder="sk-..." />
          </div>
          <div className="ag-switch-row">
            <span>设为默认模型</span>
            <Switch checked={pDefault} onChange={setPDefault} aria-label="设为默认模型" />
          </div>
          <div className="ag-switch-row">
            <span>启用</span>
            <Switch checked={pEnabled} onChange={setPEnabled} aria-label="启用模型" />
          </div>
        </div>
      </Modal>
    </div>
  );
}
