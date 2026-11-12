import { useEffect } from 'react';

/** 全局快捷键：⌘/Ctrl + K 命令面板，⌘/Ctrl + B 折叠侧栏（Esc 由各浮层自行处理） */
export function useHotkeys(map: Record<string, () => void>) {
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey) || e.altKey || e.shiftKey) return;
      const fn = map[e.key.toLowerCase()];
      if (!fn) return;
      e.preventDefault();
      fn();
    };
    window.addEventListener('keydown', on);
    return () => window.removeEventListener('keydown', on);
  });
}
