import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from 'react';
import { useNavigate } from 'react-router-dom';
import { FLAT } from '../config/menu';
import { Icon, type IconName } from '../icons';
import { useGlobalStatus } from '../layout/globalStatus';
import { useLayout } from '../layout/layoutStore';
import { api } from '../lib/api';
import { hotkey } from '../lib/platform';
import { useVenues } from '../lib/venues';
import { botHealth } from '../pages/bots/status';
import { pauseAllBots } from '../pages/risk/killActions';
import { Modal } from '../ui/Modal';
import { confirm } from '../ui/confirm';
import { Kbd } from '../ui/misc';

interface Cmd {
  id: string;
  group: '页面' | '操作' | 'Bot' | '匹配对' | '账户' | '策略模板';
  label: string;
  hint?: string;
  icon: IconName;
  keywords?: string;
  shortcut?: string;
  run: () => void;
}

/** 实体（Bot / 匹配对 / 账户 / 模板）只在输入了关键词之后才出现，不然一打开面板就是一长串 */
const ENTITY_GROUPS: Cmd['group'][] = ['Bot', '匹配对', '账户', '策略模板'];

interface PairLegBrief {
  symbol: string;
  exchange?: string;
  venue?: string;
}

interface PairBrief {
  id: number;
  symbol: string;
  leg_a?: PairLegBrief;
  leg_b?: PairLegBrief;
  hl?: PairLegBrief;
  lt?: PairLegBrief;
}

interface Entities {
  pairs: PairBrief[];
  accounts: { id: number; label: string; exchange: string }[];
  strategies: { id: number; name: string; version: number }[];
}

function highlight(text: string, q: string): ReactNode {
  const i = q ? text.toLowerCase().indexOf(q.toLowerCase()) : -1;
  if (i < 0) return text;
  return (
    <>
      {text.slice(0, i)}
      <mark>{text.slice(i, i + q.length)}</mark>
      {text.slice(i + q.length)}
    </>
  );
}

/** ⌘K 命令面板：页面跳转、布局 / 主题操作、业务动作（暂停所有 Bot 的开仓）、按名字找 Bot / 匹配对 / 账户 / 策略模板，纯键盘可用 */
export function CommandPalette() {
  const { paletteOpen, setPaletteOpen, prefs, collapsed, setPref, toggleCollapsed, setSettingsOpen } = useLayout();
  const navigate = useNavigate();
  const { data: global } = useGlobalStatus();
  const { venueName, venueShort } = useVenues();
  const [ents, setEnts] = useState<Entities>({ pairs: [], accounts: [], strategies: [] });
  const [q, setQ] = useState('');
  const [active, setActive] = useState(0);
  const listRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (paletteOpen) {
      setQ('');
      setActive(0);
    }
  }, [paletteOpen]);

  // 打开面板时拉一次匹配对 / 账户 / 模板列表（Bot 直接用全局状态里的）；拉不到就没有那几类结果，不影响别的
  useEffect(() => {
    if (!paletteOpen) return;
    let live = true;
    void Promise.allSettled([api.get<{ pairs: Entities['pairs'] }>('/api/market-pairs'), api.get<{ accounts: Entities['accounts'] }>('/api/accounts'), api.get<Entities['strategies']>('/api/strategies')]).then(([p, a, st]) => {
      if (!live) return;
      setEnts({ pairs: p.status === 'fulfilled' ? p.value.pairs : [], accounts: a.status === 'fulfilled' ? a.value.accounts : [], strategies: st.status === 'fulfilled' ? st.value : [] });
    });
    return () => {
      live = false;
    };
  }, [paletteOpen]);

  const commands = useMemo<Cmd[]>(
    () => [
      ...FLAT.map<Cmd>((f) => ({ id: `go:${f.path}`, group: '页面', label: f.label, hint: [f.group, f.parent].filter(Boolean).join(' / '), icon: f.icon, keywords: f.keywords, run: () => navigate(f.path) })),
      { id: 'theme:dark', group: '操作', label: '切换到深色主题', icon: 'moon', keywords: 'theme dark 主题 夜间', run: () => setPref('theme', 'dark') },
      { id: 'theme:light', group: '操作', label: '切换到浅色主题', icon: 'sun', keywords: 'theme light 主题 白天', run: () => setPref('theme', 'light') },
      { id: 'theme:system', group: '操作', label: '主题跟随系统', icon: 'monitor', keywords: 'theme system 主题', run: () => setPref('theme', 'system') },
      { id: 'sidebar', group: '操作', label: collapsed ? '展开侧边栏' : '收起侧边栏', icon: 'panelLeft', shortcut: hotkey('B'), keywords: 'sidebar 侧栏 折叠', run: toggleCollapsed },
      { id: 'tabs', group: '操作', label: prefs.showTabs ? '隐藏标签栏' : '显示标签栏', icon: 'layers', keywords: 'tabs 标签', run: () => setPref('showTabs', !prefs.showTabs) },
      { id: 'boxed', group: '操作', label: prefs.boxed ? '内容区改为铺满' : '内容区改为定宽', icon: 'panelLeft', keywords: 'width 宽度 定宽', run: () => setPref('boxed', !prefs.boxed) },
      { id: 'compact', group: '操作', label: prefs.compact ? '切换到舒适密度' : '切换到紧凑密度', icon: 'sliders', keywords: 'density 密度 紧凑', run: () => setPref('compact', !prefs.compact) },
      { id: 'settings', group: '操作', label: '打开布局设置', icon: 'sliders', keywords: 'layout settings 布局 设置', run: () => setSettingsOpen(true) },
      {
        id: 'pause-all',
        group: '操作',
        label: '暂停所有 Bot 的开仓',
        hint: '已有仓位照常管理',
        icon: 'pause',
        keywords: 'pause all 暂停 全部 紧急 停止开仓',
        run: () => {
          void confirm({ title: '暂停所有 Bot 的开仓？', description: '已有的仓位照常管理和平仓；之后要逐个手动「恢复交易」。', confirmText: '暂停' }).then((ok) => ok && pauseAllBots());
        },
      },
      { id: 'kill', group: '操作', label: '去全局风控（Kill L1–L4）', hint: '顶栏的「紧急」按钮在任何页面都能用', icon: 'siren', keywords: 'kill 紧急 熔断 平仓 停机 风控', run: () => navigate('/risk') },
      ...(global?.bots ?? []).map<Cmd>((b) => ({ id: `bot:${b.id}`, group: 'Bot', label: b.name, hint: `${b.mode === 'live' ? '实盘' : '纸面'} · ${botHealth(b).text}`, icon: 'bot', keywords: `${b.strategy_name} ${b.pairs.map((p) => p.symbol).join(' ')}`, run: () => navigate(`/bots?bot=${b.id}`) })),
      ...ents.pairs.map<Cmd>((p) => {
        const a = p.leg_a ?? p.hl;
        const b = p.leg_b ?? p.lt;
        const va = a?.venue ?? a?.exchange ?? 'hyperliquid';
        const vb = b?.venue ?? b?.exchange ?? 'lighter';
        return {
          id: `pair:${p.id}`,
          group: '匹配对',
          label: p.symbol,
          hint: `${venueShort(va)} ${a?.symbol ?? '—'} ↔ ${venueShort(vb)} ${b?.symbol ?? '—'}`,
          keywords: `${venueName(va)} ${venueName(vb)} ${a?.symbol ?? ''} ${b?.symbol ?? ''}`,
          icon: 'link',
          run: () => navigate('/markets'),
        };
      }),
      ...ents.accounts.map<Cmd>((a) => ({ id: `acct:${a.id}`, group: '账户', label: a.label, hint: venueName(a.exchange), keywords: a.exchange, icon: 'wallet', run: () => navigate('/accounts') })),
      ...ents.strategies.map<Cmd>((st) => ({ id: `strat:${st.id}`, group: '策略模板', label: st.name, hint: `v${st.version}`, icon: 'workflow', run: () => navigate('/strategies') })),
    ],
    [navigate, collapsed, prefs.showTabs, prefs.boxed, prefs.compact, setPref, toggleCollapsed, setSettingsOpen, global?.bots, ents, venueName, venueShort],
  );

  const results = useMemo(() => {
    const s = q.trim().toLowerCase();
    if (!s) return commands.filter((c) => !ENTITY_GROUPS.includes(c.group));
    return commands.filter((c) => `${c.label} ${c.hint ?? ''} ${c.keywords ?? ''}`.toLowerCase().includes(s));
  }, [q, commands]);

  useEffect(() => setActive(0), [q]);
  useEffect(() => {
    listRef.current?.querySelector('[data-active="true"]')?.scrollIntoView({ block: 'nearest' });
  }, [active, results]);

  const run = (c: Cmd | undefined) => {
    if (!c) return;
    setPaletteOpen(false);
    c.run();
  };

  const onKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    const n = results.length;
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (n) setActive((i) => (i + 1) % n);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (n) setActive((i) => (i - 1 + n) % n);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      run(results[active]);
    }
  };

  let lastGroup = '';
  return (
    <Modal open={paletteOpen} onClose={() => setPaletteOpen(false)} bare placement="top" width={600} aria-label="命令面板">
      <div className="cmdk">
        <div className="cmdk-input">
          <Icon name="search" size={17} />
          <input
            type="text"
            value={q}
            placeholder="搜索页面、Bot、品种、账户，或输入操作，例如「暂停」「深色」…"
            aria-label="搜索命令"
            role="combobox"
            aria-expanded="true"
            aria-controls="cmdk-list"
            aria-activedescendant={results[active] ? `cmdk-${active}` : undefined}
            autoComplete="off"
            spellCheck={false}
            onChange={(e) => setQ(e.target.value)}
            onKeyDown={onKeyDown}
          />
          <Kbd>Esc</Kbd>
        </div>
        <div ref={listRef} id="cmdk-list" role="listbox" className="cmdk-list">
          {results.length === 0 && (
            <div className="cmdk-empty">
              没有找到「{q}」
              <span>换个关键词试试，例如页面名或「主题」</span>
            </div>
          )}
          {results.map((c, i) => {
            const head = c.group !== lastGroup ? c.group : null;
            lastGroup = c.group;
            return (
              <div key={c.id}>
                {head && <div className="cmdk-group">{head}</div>}
                <div id={`cmdk-${i}`} role="option" aria-selected={i === active} data-active={i === active} className="cmdk-item" onMouseMove={() => active !== i && setActive(i)} onClick={() => run(c)}>
                  <span className="cmdk-ico">
                    <Icon name={c.icon} size={16} />
                  </span>
                  <span className="cmdk-label">{highlight(c.label, q.trim())}</span>
                  {c.hint && <span className="cmdk-hint">{c.hint}</span>}
                  {c.shortcut && <Kbd>{c.shortcut}</Kbd>}
                  {i === active && <Icon name="enter" size={14} className="cmdk-enter" />}
                </div>
              </div>
            );
          })}
        </div>
        <div className="cmdk-ft">
          <span>
            <Kbd>↑</Kbd>
            <Kbd>↓</Kbd> 选择
          </span>
          <span>
            <Kbd>↵</Kbd> 执行
          </span>
          <span>
            <Kbd>Esc</Kbd> 关闭
          </span>
        </div>
      </div>
    </Modal>
  );
}
