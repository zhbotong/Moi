import { useRef, type KeyboardEvent, type ReactNode } from 'react';
import { cn } from '../lib/cn';
import { hotkey } from '../lib/platform';
import { Button } from '../ui/Button';
import { Drawer } from '../ui/Modal';
import { toast } from '../ui/Toast';
import { Segmented, Switch } from '../ui/controls';
import { ACCENTS, useLayout, type ThemePref } from './layoutStore';

function Row({ id, label, hint, children }: { id: string; label: string; hint?: string; children: ReactNode }) {
  return (
    <div className="set-row">
      <div className="set-text">
        <div id={id} className="set-label">
          {label}
        </div>
        {hint && <div className="set-hint">{hint}</div>}
      </div>
      {children}
    </div>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="set-section">
      <h3 className="set-title">{title}</h3>
      {children}
    </section>
  );
}

/** 布局设置抽屉：所有开关即时生效，并持久化到 localStorage */
export function LayoutSettingsDrawer() {
  const { prefs, setPref, resetPrefs, settingsOpen, setSettingsOpen } = useLayout();
  const swatches = useRef<HTMLDivElement>(null);
  // 单选组的键盘约定：组里只有选中的那个在 Tab 顺序里，方向键换颜色
  const onSwatchKey = (e: KeyboardEvent<HTMLDivElement>) => {
    const d = e.key === 'ArrowRight' || e.key === 'ArrowDown' ? 1 : e.key === 'ArrowLeft' || e.key === 'ArrowUp' ? -1 : 0;
    if (!d) return;
    e.preventDefault();
    const i = ACCENTS.findIndex((a) => a.id === prefs.accent);
    setPref('accent', ACCENTS[(i + d + ACCENTS.length) % ACCENTS.length].id);
    requestAnimationFrame(() => swatches.current?.querySelector<HTMLElement>('[aria-checked="true"]')?.focus());
  };
  return (
    <Drawer
      open={settingsOpen}
      onClose={() => setSettingsOpen(false)}
      width={360}
      title="布局设置"
      description="修改立即生效，刷新后依然保留。"
      footer={
        <>
          <Button
            variant="ghost"
            onClick={() => {
              resetPrefs();
              toast.success('已恢复默认布局');
            }}
          >
            恢复默认
          </Button>
          <Button variant="primary" onClick={() => setSettingsOpen(false)}>
            完成
          </Button>
        </>
      }
    >
      <Section title="外观">
        <div className="set-block">
          <div className="set-label" id="set-theme">
            主题
          </div>
          <Segmented<ThemePref>
            aria-label="主题"
            className="set-seg"
            value={prefs.theme}
            onChange={(v) => setPref('theme', v)}
            options={[
              { value: 'light', label: '浅色', icon: 'sun' },
              { value: 'dark', label: '深色', icon: 'moon' },
              { value: 'system', label: '系统', icon: 'monitor' },
            ]}
          />
        </div>
        <div className="set-block">
          <div className="set-label" id="set-accent">
            强调色
          </div>
          <div ref={swatches} className="swatches" role="radiogroup" aria-labelledby="set-accent" onKeyDown={onSwatchKey}>
            {ACCENTS.map((a) => (
              <button
                key={a.id}
                type="button"
                role="radio"
                aria-checked={prefs.accent === a.id}
                aria-label={a.label}
                tabIndex={prefs.accent === a.id ? 0 : -1}
                className={cn('swatch', prefs.accent === a.id && 'is-on')}
                style={{ ['--c' as string]: a.color }}
                onClick={() => setPref('accent', a.id)}
              />
            ))}
          </div>
          <div className="set-hint">强调色特意避开了涨跌 / 危险用的绿和红，主按钮不会和它们混在一起。</div>
        </div>
      </Section>

      <Section title="导航">
        <Row id="set-collapsed" label="收起侧边栏" hint={`快捷键 ${hotkey('B')}。平板宽度（1024px 以下）自动收起，手机上变抽屉`}>
          <Switch aria-labelledby="set-collapsed" checked={prefs.collapsed} onChange={(v) => setPref('collapsed', v)} />
        </Row>
        <Row id="set-tabs" label="显示标签栏" hint="已打开的页面以标签形式保留（默认关：一共 6 个页面，侧栏够用）">
          <Switch aria-labelledby="set-tabs" checked={prefs.showTabs} onChange={(v) => setPref('showTabs', v)} />
        </Row>
      </Section>

      <Section title="内容区">
        <Row id="set-boxed" label="内容定宽" hint="最大 1240px 居中，适合大屏阅读">
          <Switch aria-labelledby="set-boxed" checked={prefs.boxed} onChange={(v) => setPref('boxed', v)} />
        </Row>
        <Row id="set-compact" label="紧凑密度" hint="缩小间距与行高，一屏放更多数据">
          <Switch aria-labelledby="set-compact" checked={prefs.compact} onChange={(v) => setPref('compact', v)} />
        </Row>
      </Section>
    </Drawer>
  );
}
