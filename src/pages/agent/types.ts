export interface AgentProvider {
  id: number;
  name: string;
  protocol: 'openai' | 'anthropic' | 'gemini';
  base_url: string;
  model: string;
  api_key_hint: string;
  has_api_key: boolean;
  is_default: boolean;
  enabled: boolean;
  timeout_ms: number;
  max_tokens: number;
  created_at: number;
  updated_at: number;
}

export interface AgentToken {
  id: number;
  name: string;
  token_hint: string;
  scope: 'readonly' | 'paper_ops';
  revoked_at: number | null;
  last_used_at: number | null;
  created_at: number;
}

export interface AgentSession {
  id: number;
  title: string;
  source: string;
  provider_id: number | null;
  status: 'idle' | 'running' | 'error';
  last_error: string;
  created_at: number;
  updated_at: number;
}

export interface ToolCallItem {
  id: string;
  name: string;
  arguments: Record<string, unknown>;
}

export interface AgentMessage {
  id: number;
  session_id: number;
  role: 'user' | 'assistant' | 'tool' | 'system';
  content: string;
  tool_calls_json: string | null;
  tool_call_id: string | null;
  tool_name: string | null;
  usage_json: string | null;
  created_at: number;
}

export interface AgentProposal {
  id: number;
  session_id: number | null;
  source: string;
  action_kind: string;
  target_summary: string;
  payload_json: string;
  preview_json: string;
  rationale: string;
  status: 'pending' | 'approved' | 'rejected' | 'expired' | 'executed' | 'failed';
  result_json: string | null;
  reviewed_by: string | null;
  reviewed_at: number | null;
  expires_at: number;
  created_at: number;
}

export interface AgentSignal {
  id: number;
  bot_id: number;
  symbol: string;
  bias: 'long' | 'short' | 'flat';
  confidence: number;
  ttl_ms: number;
  max_notional_scale: number;
  rationale: string;
  source: string;
  accepted: boolean;
  reject_reason: string;
  created_at: number;
}
