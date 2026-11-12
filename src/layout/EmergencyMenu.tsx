import { useEffect, useRef, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { clearKill, KILLS, KILL_HOLD_MS, pauseAllBots, sendKill } from '../pages/risk/killActions';
import { Button } from '../ui/Button';
import { Floating } from '../ui/Floating';
import { HoldButton } from '../ui/HoldButton';
import { useGlobalStatus } from './globalStatus';

/**
 * 顶栏的「紧急」按钮：在任何页面一步够到 暂停所有 Bot 的开仓 / Kill L1–L4 / 解除 Kill。
 * 以前 Kill 只在「全局风控」页里，半夜要先找到那个页面。L1 / L2 一击生效；L3（市价平真仓）和 L4（撤单停机）要按住 0.6 秒。
 */
export function EmergencyMenu() {
  const { data, refresh } = useGlobalStatus();
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const ref = useRef<HTMLSpanElement>(null);
  const panel = useRef<HTMLDivElement>(null);
  const navigate = useNavigate();

  useEffect(() => {
    if (open) panel.current?.focus({ preventScroll: true });
  }, [open]);

  const risk = data?.risk ?? null;
  const level = risk?.kill_level ?? 0;
  const liveRunning = (data?.bots ?? []).filter((b) => b.mode === 'live' && b.state === 'running').length;
  const unavailable = !data || !risk;

  const run = async (f: () => Promise<boolean>, close = true) => {
    setBusy(true);
    try {
      const ok = await f();
      await refresh();
      if (ok && close) setOpen(false);
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <span ref={ref} className="dd">
        <Button size="sm" variant={level > 0 ? 'danger' : 'secondary'} icon="siren" className="emg-btn" aria-haspopup="dialog" aria-expanded={open} aria-label={level > 0 ? `紧急控制（Kill L${level} 生效中）` : '紧急控制'} onClick={() => setOpen((o) => !o)}>
          紧急
        </Button>
      </span>
      <Floating
        open={open}
        anchor={ref}
        placement="bottom-end"
        role="dialog"
        aria-label="紧急控制"
        className="pop emg-pop"
        onClose={(r) => {
          setOpen(false);
          if (r === 'escape') ref.current?.querySelector('button')?.focus();
        }}
      >
        <div ref={panel} tabIndex={-1} className="emg-panel">
          <div className="emg-hd">
            <strong>紧急控制</strong>
            {level > 0 ? <span className="emg-state is-bad">Kill L{level} 生效中</span> : <span className="emg-state">没有 Kill</span>}
          </div>
          {liveRunning > 0 && (
            <p className="emg-live" role="alert">
              有 {liveRunning} 个实盘 Bot 在运行：L3 会向交易所发 reduce-only 平仓单，L4 会撤掉全部挂单并停机。
            </p>
          )}
          {unavailable ? (
            <p className="emg-note">{data ? '策略运行时没有启用，没有可控制的 Bot。' : '还没有连上后端。'}</p>
          ) : (
            <ul className="emg-list">
              <li>
                <div className="emg-tx">
                  <b>暂停所有 Bot 的开仓</b>
                  <span>已有仓位照常管理</span>
                </div>
                <Button size="sm" disabled={busy} onClick={() => void run(pauseAllBots)}>
                  执行
                </Button>
              </li>
              {KILLS.map((k) => (
                <li key={k.level}>
                  <div className="emg-tx">
                    <b>Kill {k.label}</b>
                    <span>{k.hint}</span>
                  </div>
                  {k.hold ? (
                    <HoldButton size="sm" variant="danger" holdMs={KILL_HOLD_MS} disabled={busy || level >= k.level} aria-label={`按住 ${KILL_HOLD_MS / 1000} 秒执行 Kill ${k.label}`} onHold={() => void run(() => sendKill(k.level))}>
                      按住 {KILL_HOLD_MS / 1000} 秒
                    </HoldButton>
                  ) : (
                    <Button size="sm" disabled={busy || level >= k.level} onClick={() => void run(() => sendKill(k.level))}>
                      执行
                    </Button>
                  )}
                </li>
              ))}
            </ul>
          )}
          <div className="emg-ft">
            {level > 0 && (
              <Button size="sm" variant="primary" icon="unlock" disabled={busy} onClick={() => void run(clearKill, false)}>
                解除 Kill
              </Button>
            )}
            <Button
              size="sm"
              variant="ghost"
              onClick={() => {
                setOpen(false);
                navigate('/risk');
              }}
            >
              打开全局风控
            </Button>
          </div>
        </div>
      </Floating>
    </>
  );
}
