import { api, errorMessage } from '../../lib/api';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';

/** Kill 的四个等级。L3 / L4 不可逆（市价平真仓 / 撤单停机），界面上用「按住」触发，避免误触；L1 / L2 仍然一击 */
export const KILLS = [
  { level: 1, label: 'L1 禁止开仓', hint: '不再开新仓；已有的仓位照常管理和平仓', hold: false },
  { level: 2, label: 'L2 只减仓', hint: '只允许平仓，不允许任何加仓', hold: false },
  { level: 3, label: 'L3 全部平仓', hint: '暂停开仓并把全部持仓平掉（IOC）', hold: true },
  { level: 4, label: 'L4 全撤停机', hint: '撤掉全部挂单并停机——最后手段', hold: true },
] as const;

/** 按住多久才触发 L3 / L4（毫秒） */
export const KILL_HOLD_MS = 600;

export const killText = (l: number) => KILLS.find((k) => k.level === l)?.hint ?? '';

/** 发出 Kill。成功返回 true；失败的 toast 停留更久（半夜出错要来得及看到） */
export async function sendKill(level: number): Promise<boolean> {
  try {
    await api.post('/api/risk/kill', { level });
    toast.warning({ title: `已发出 Kill L${level}`, description: `${killText(level)}。已对所有运行中的 Bot 生效，重启后保持，解除前不能恢复交易。`, duration: 8000 });
    return true;
  } catch (e) {
    toast.error({ title: 'Kill 失败', description: errorMessage(e), duration: 15000 });
    return false;
  }
}

/** 解除 Kill（要确认：解除后 Bot 仍是暂停状态，要逐个手动恢复） */
export async function clearKill(): Promise<boolean> {
  const ok = await confirm({ title: '解除 Kill？', description: '解除后 Bot 仍然是暂停状态，需要你逐个手动恢复交易。', confirmText: '解除 Kill' });
  if (!ok) return false;
  try {
    await api.post('/api/risk/clear-kill');
    toast.success('已解除 Kill');
    return true;
  } catch (e) {
    toast.error({ title: '解除失败', description: errorMessage(e) });
    return false;
  }
}

/** 暂停所有 Bot 的开仓（已有仓位照常管理） */
export async function pauseAllBots(): Promise<boolean> {
  try {
    const r = await api.post<{ paused: number }>('/api/risk/pause-all');
    toast.info(r.paused ? `已暂停 ${r.paused} 个 Bot` : '没有运行中的 Bot');
    return true;
  } catch (e) {
    toast.error({ title: '暂停失败', description: errorMessage(e), duration: 12000 });
    return false;
  }
}
