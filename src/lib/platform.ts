export const IS_MAC = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/.test(navigator.platform);
export const MOD = IS_MAC ? '⌘' : 'Ctrl';

/** 快捷键展示文案：hotkey('K') → ⌘K / Ctrl+K */
export const hotkey = (k: string) => (IS_MAC ? `⌘${k}` : `Ctrl+${k}`);
