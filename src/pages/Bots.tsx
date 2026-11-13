import { useEffect, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import { api, ApiError, errorMessage } from '../lib/api';
import { usePolling } from '../lib/usePolling';
import { PageHeader } from '../layout/PageContainer';
import { Button } from '../ui/Button';
import { BackendDown } from '../ui/BackendDown';
import { StaleBanner } from '../ui/StaleBanner';
import { toast } from '../ui/Toast';
import { confirm } from '../ui/confirm';
import { Card, Empty, Skeleton } from '../ui/misc';
import { BotDetail, DETAIL_TABS, type DetailFocus } from './bots/BotDetail';
import { BotForm } from './bots/BotForm';
import { takePreset, type BotPreset } from './bots/preset';
import { LiveGate } from './bots/LiveGate';
import { BotsTable, type BotActions } from './bots/BotsTable';
import { STOP_WAIT_SECS, type Bot } from './bots/types';
import { useBotsData } from './bots/useBotsData';

/**
 * Bot 管理：策略模板的运行实例。选一个模板 + 一批已确认的匹配对，在纸面里跑起来——
 * 吃两边的真实行情，成交由本地的模拟交易所按保守模型撮合；不读密钥、不下真单。
 * 一律以暂停状态启动，要手动恢复交易；全局 kill 随时一键生效。
 */
export default function Bots() {
  const { phase, error, bots, strategies, pairs, runtime, staleSince, reload, refresh } = useBotsData();
  const [form, setForm] = useState<{ bot: Bot | null; preset?: BotPreset | null } | null>(null);
  const [detailId, setDetailId] = useState<number | null>(null);
  const [focus, setFocus] = useState<DetailFocus | null>(null);
  /** 正在走“进入实盘”流程的 Bot */
  const [gate, setGate] = useState<Bot | null>(null);
  const [busy, setBusy] = useState<Set<number>>(new Set());

  // 列表里的状态与盈亏：每 2 秒刷新
  usePolling(refresh, 2000, phase === 'ready');

  // 从告警 / 总览点过来（`/bots?bot=<id>&tab=events&event=<事件 id>`）：直接打开那个 Bot 的详情（落在指定标签、高亮那条事件），然后把参数从地址里拿掉
  const [params, setParams] = useSearchParams();
  useEffect(() => {
    // 从回测报告点「新建 Bot」过来（`/bots?new=preset`）：打开新建表单，初始值是回测的设置
    if (params.get('new') === 'preset') {
      const preset = takePreset();
      if (preset) setForm({ bot: null, preset });
      setParams({}, { replace: true });
      return;
    }
    const id = Number(params.get('bot'));
    if (!id) return;
    const tab = params.get('tab');
    const event = Number(params.get('event'));
    setDetailId(id);
    setFocus(tab && (DETAIL_TABS as readonly string[]).includes(tab) ? { tab: tab as DetailFocus['tab'], event: event > 0 ? event : null, nonce: Date.now() } : null);
    setParams({}, { replace: true });
  }, [params, setParams]);

  const withBusy = async (id: number, f: () => Promise<void>) => {
    setBusy((s) => new Set(s).add(id));
    try {
      await f();
    } finally {
      setBusy((s) => {
        const n = new Set(s);
        n.delete(id);
        return n;
      });
      await refresh();
    }
  };

  const actions: BotActions = {
    onOpen: (b) => {
      setFocus(null);
      setDetailId(b.id);
    },
    onEdit: (b) => setForm({ bot: b }),
    onStart: (b) => {
      // 实盘 Bot 不能直接启动：必须走预检 → 确认 → 武装
      if (b.mode === 'live') {
        setGate(b);
        return;
      }
      void withBusy(b.id, async () => {
        try {
          await api.post(`/api/bots/${b.id}/start`);
          toast.success({ title: `「${b.name}」已启动`, description: '暂停状态：先看一会儿信号，确认没问题再点「恢复交易」。' });
        } catch (e) {
          toast.error({ title: '启动失败', description: errorMessage(e) });
        }
      });
    },
    onResume: (b) =>
      void withBusy(b.id, async () => {
        if (b.mode === 'live') {
          const ok = await confirm({ title: `恢复「${b.name}」的实盘交易？`, description: '从现在起这个 Bot 会用真钱向两个交易所下单。你随时可以在「全局风控」里一键 Kill。', confirmText: '恢复实盘交易', danger: true });
          if (!ok) return;
        }
        try {
          await api.post(`/api/bots/${b.id}/resume`);
          toast.success(`「${b.name}」已恢复交易（${b.mode === 'live' ? '实盘' : '纸面'}）`);
        } catch (e) {
          toast.warning({ title: '没能恢复交易', description: errorMessage(e) });
        }
      }),
    onPause: (b) =>
      void withBusy(b.id, async () => {
        try {
          await api.post(`/api/bots/${b.id}/pause`);
          toast.info(`「${b.name}」已暂停：不再开新仓，已有的仓位照常管理和平仓`);
        } catch (e) {
          toast.error({ title: '暂停失败', description: errorMessage(e) });
        }
      }),
    onStop: (b, flatten) =>
      void withBusy(b.id, async () => {
        const live = b.mode === 'live';
        const ok = await confirm({
          title: flatten ? `停止「${b.name}」？` : `立即停止「${b.name}」？`,
          description: live
            ? flatten
              ? `会先暂停开仓并向交易所发 reduce-only 平仓单把真实仓位平掉（最多等 ${STOP_WAIT_SECS} 秒），再停止。`
              : '直接停止，不平仓。之后没有任何东西盯着这些真实仓位——持仓和未对冲的风险都留在交易所上，要你自己去处理。'
            : flatten ? `会先暂停开仓并平掉未平的模拟仓位（最多等 ${STOP_WAIT_SECS} 秒），再停止。` : '直接停止，不平仓。纸面的模拟持仓本来就不跨重启保留，所以这些仓位会就此作废；它们的盈亏不会记入已实现。',
          confirmText: flatten ? '停止' : '立即停止',
          // 不平仓直接停：实盘会把真仓位留在交易所上，才算危险；纸面的模拟仓位作废无所谓
          danger: live && !flatten,
        });
        if (!ok) return;
        try {
          const r = await api.post<{ bot: { state: string }; outcome: { flat: boolean; open_lots: number } }>(`/api/bots/${b.id}/stop`, { how: flatten ? 'flatten' : 'hold' });
          if (r.outcome.flat) toast.success(`「${b.name}」已停止`);
          else if (flatten && r.bot.state === 'running') toast.warning({ title: `「${b.name}」平仓尚未完成`, description: `还有 ${r.outcome.open_lots} 个 lot。Bot 继续运行、守护并尝试平仓；请检查交易所仓位，稍后可重试停止。` });
          else toast.warning({ title: `「${b.name}」已停止`, description: live ? `还有 ${r.outcome.open_lots} 个 lot 没来得及平：真实仓位还在交易所上，需要你去处理` : `还有 ${r.outcome.open_lots} 个模拟 lot 没来得及平（纸面持仓不会保留）` });
        } catch (e) {
          toast.error({ title: '停止失败', description: errorMessage(e) });
        }
      }),
    onDelete: (b) =>
      void withBusy(b.id, async () => {
        const ok = await confirm({ title: `删除「${b.name}」？`, description: '它的事件记录和盈亏历史会一并删除，不能恢复。', confirmText: '删除', danger: true });
        if (!ok) return;
        try {
          await api.delete(`/api/bots/${b.id}`);
          toast.success(`已删除「${b.name}」`);
          if (detailId === b.id) setDetailId(null);
        } catch (e) {
          toast.error({ title: '删除失败', description: e instanceof ApiError ? e.message : errorMessage(e) });
        }
      }),
  };

  const header = (
    <PageHeader
      title="Bot 管理"
      description="Bot 是策略模板的运行实例：一个模板 + 一批已确认的匹配对。纸面吃两边的真实行情、成交由本地的模拟交易所撮合，不读密钥、不下真单；实盘要先在配置文件里打开总闸，并经过预检和确认。"
      actions={
        phase === 'ready' && (
          <Button variant="primary" icon="plus" onClick={() => setForm({ bot: null })}>
            新建 Bot
          </Button>
        )
      }
    />
  );

  if (phase === 'loading')
    return (
      <>
        {header}
        <Card>
          <div className="ov-skel">
            <Skeleton h={54} />
            <Skeleton h={54} />
            <Skeleton h={54} />
          </div>
        </Card>
      </>
    );

  if (phase === 'down')
    return (
      <>
        {header}
        <Card>
          <BackendDown what="Bot 管理" onRetry={() => void reload()} />
        </Card>
      </>
    );

  const detail = bots.find((b) => b.id === detailId) ?? null;
  return (
    <>
      {header}
      <StaleBanner since={staleSince} />
      {error && <p className="form-err">{error}</p>}
      {bots.some((b) => b.mode === 'live' && b.state === 'running') && (
        <div className="callout callout-bad live-banner" role="alert">
          <b>实盘运行中：</b>
          {bots.filter((b) => b.mode === 'live' && b.state === 'running').map((b) => `「${b.name}」`).join('、')} 正在（或随时可能）用真钱下单。Kill 在「全局风控」里随时一键生效。
        </div>
      )}
      {runtime && !runtime.enabled && (
        <div className="callout callout-warn bots-callout">
          策略运行时没有启用（配置里 <code>[strategy] enabled = false</code>）：可以新建和编辑 Bot，但启动不了。
        </div>
      )}
      <BotsTable bots={bots} busy={busy} actions={actions} onCreate={() => setForm({ bot: null })} />
      <BotForm
        open={form != null}
        bot={form?.bot ?? null}
        preset={form?.preset ?? null}
        bots={bots}
        strategies={strategies}
        pairs={pairs}
        runtime={runtime}
        onClose={() => setForm(null)}
        onSaved={async (id) => {
          await reload();
          if (!form?.bot) setDetailId(id);
        }}
      />
      <BotDetail bot={detail} focus={focus} staleSince={staleSince} open={detailId != null && detail != null} onClose={() => setDetailId(null)} actions={actions} busy={detail ? busy.has(detail.id) : false} onEdit={(b) => setForm({ bot: b })} onRefresh={refresh} />
      <LiveGate bot={gate} probationUsd={runtime?.live?.probation_u_usd} probationRequired={runtime?.live?.require_probation !== false} onClose={() => setGate(null)} onStarted={refresh} />
    </>
  );
}
