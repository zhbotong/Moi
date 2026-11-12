import { Floating } from './Floating';
import { Menu, type MenuEntry } from './Menu';

/** 自绘右键菜单：point 非空即打开。调用方需在 onContextMenu 里 preventDefault 屏蔽浏览器原生菜单 */
export function ContextMenu({ point, items, onClose }: { point: { x: number; y: number } | null; items: MenuEntry[]; onClose: () => void }) {
  return (
    <Floating open={!!point} point={point} onClose={onClose} placement="bottom-start" offset={2} className="pop menu-pop">
      <Menu items={items} onClose={onClose} />
    </Floating>
  );
}
