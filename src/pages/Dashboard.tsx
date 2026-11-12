import { PageHeader } from '../layout/PageContainer';
import { useGlobalStatus } from '../layout/globalStatus';
import { BackendDown } from '../ui/BackendDown';
import { Button } from '../ui/Button';
import { StaleBanner } from '../ui/StaleBanner';
import { Card, Empty, Skeleton } from '../ui/misc';
import { AccountsCard } from './dashboard/AccountsCard';
import { AlertsCard } from './dashboard/AlertsCard';
import { AttentionStrip } from './dashboard/AttentionStrip';
import { BotsCard } from './dashboard/BotsCard';
import { OverviewKpis } from './dashboard/OverviewKpis';
import { PnlCard } from './dashboard/PnlCard';
import { SystemCard } from './dashboard/SystemCard';

/**
 * 总览：所有 Bot 的运行状态与盈亏、风控和敞口、最近的告警、系统状态、交易所账户。
 * 全部来自后端已有的只读接口；实盘和纸面分开算（纸面是模拟盈亏，不能和真钱加在一起）。
 */
export default function Dashboard() {
  const { phase, error, data, staleSince, reload } = useGlobalStatus();

  const header = <PageHeader title="总览" description="所有 Bot 的运行状态与盈亏、风控、敞口、告警和交易所账户一览。实盘和纸面分开算；每 3 秒刷新。" />;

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

  if (phase === 'down' || !data)
    return (
      <>
        {header}
        <Card>
          {phase === 'down' ? (
          <BackendDown what="总览" auto onRetry={() => void reload()} />
        ) : (
          <Empty
            icon="plug"
            title="总览暂时不可用"
            description={error ?? '没有取到数据'}
            actions={
              <Button icon="refresh" onClick={() => void reload()}>
                重试
              </Button>
            }
          />
        )}
        </Card>
      </>
    );

  return (
    <>
      {header}
      <StaleBanner since={staleSince} />
      {error && <p className="form-err">{error}</p>}
      <div className="dg">
        <AttentionStrip data={data} />
        <OverviewKpis data={data} />
        <div className="col-8">
          <BotsCard bots={data.bots} />
        </div>
        <div className="col-4">
          <AlertsCard alerts={data.alerts} />
        </div>
        <div className="col-8">
          <PnlCard bots={data.bots} />
        </div>
        <div className="col-4">
          <SystemCard data={data} />
        </div>
        <div className="col-12">
          <AccountsCard />
        </div>
      </div>
    </>
  );
}
