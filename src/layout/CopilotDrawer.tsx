import { useLocation } from 'react-router-dom';
import { CopilotChat } from '../pages/agent/CopilotChat';
import { Drawer } from '../ui/Modal';

export function CopilotDrawer({ open, onClose }: { open: boolean; onClose: () => void }) {
  const { pathname, search } = useLocation();
  const pageContext = `用户当前正在查看后台页面：${pathname}${search}`;

  return (
    <Drawer
      open={open}
      onClose={onClose}
      title="Moi Copilot"
      description="只读诊断与 L2 提案助手（实盘变更需人工审批）"
      width={520}
    >
      <CopilotChat compact pageContext={pageContext} />
    </Drawer>
  );
}
