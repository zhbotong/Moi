import { useState } from 'react';
import { PageContainer, PageHeader } from '../layout/PageContainer';
import { Segmented } from '../ui/controls';
import { CopilotChat } from './agent/CopilotChat';
import { ProposalsPanel } from './agent/ProposalsPanel';
import { SettingsPanel } from './agent/SettingsPanel';
import { SignalsPanel } from './agent/SignalsPanel';

type AgentTab = 'chat' | 'proposals' | 'signals' | 'settings';

export default function Agent() {
  const [tab, setTab] = useState<AgentTab>('chat');
  const [pendingCount, setPendingCount] = useState<number>(0);

  return (
    <PageContainer>
      <PageHeader
        title="Agent 中心"
        description="慢周期运维与投研 Copilot、L2 人工审批队列、agent_signal 策略信号流与程序内模型/MCP 配置"
        actions={
          <Segmented<AgentTab>
            aria-label="Agent 中心视图"
            value={tab}
            onChange={setTab}
            options={[
              { value: 'chat', label: '对话与诊断', icon: 'sparkles' },
              { value: 'proposals', label: pendingCount > 0 ? `待审批提案 (${pendingCount})` : '待审批提案', icon: 'shield' },
              { value: 'signals', label: '策略信号流', icon: 'activity' },
              { value: 'settings', label: '模型与 MCP', icon: 'settings' },
            ]}
          />
        }
      />
      {tab === 'chat' && <CopilotChat />}
      {tab === 'proposals' && <ProposalsPanel onCountChange={setPendingCount} />}
      {tab === 'signals' && <SignalsPanel />}
      {tab === 'settings' && <SettingsPanel />}
    </PageContainer>
  );
}
