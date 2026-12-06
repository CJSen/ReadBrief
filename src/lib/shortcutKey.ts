import type React from "react";
import { isMac } from "./platform";

/**
 * 解析快捷键录制时的「实体键」token。
 *
 * macOS 上按住 Option(Alt) 再按字母/数字时，KeyboardEvent.key 会被合成成
 * 死键字符(å/ø/∆/¡)，导致录制出 "Alt+Å" 这类无法触发的错误组合。
 * 因此 Alt 组合下改用 e.code(物理键，不受 Option 合成影响)还原：
 *   KeyA → A，Digit1 → 1；其余键沿用 e.key(保留 Space/Enter/符号键原行为)。
 */
export function resolveShortcutKey(e: React.KeyboardEvent): string {
  if (e.altKey) {
    if (e.code.startsWith("Key")) return e.code.slice(3);
    if (e.code.startsWith("Digit")) return e.code.slice(5);
  }
  return e.key.toUpperCase();
}

/**
 * 将快捷键 token（Cmd/Ctrl/Alt/Shift 或实体键）渲染为显示标签。
 *
 * 统一用文字标签，不用 ⌘⌃⌥⇧ 符号（Windows 用户不认识 ⌃/⌥）。
 * 唯一平台差异：macOS 上 Alt 键帽显示为 Option（键上刻的就是 option），
 * Windows 保持 Alt。**仅影响显示**，存储与比较仍用加速器 token "Alt"，
 * 否则会与 tauri global-hotkey 的解析及历史配置对不上。
 */
const MOD_LABELS: Record<string, string> = {
  CMD: "Cmd",
  CTRL: "Ctrl",
  ALT: "Alt",
  SHIFT: "Shift",
};

/* macOS 的修饰键别名（仅显示层） */
const MAC_MOD_LABELS: Record<string, string> = {
  ALT: "Option",
};

let macCached: boolean | null = null;
function onMac(): boolean {
  if (macCached === null) macCached = isMac();
  return macCached;
}

export function keySymbol(k: string): string {
  if (!k || k === " ") return "Space";
  const up = k.toUpperCase();
  if (onMac()) {
    const mac = MAC_MOD_LABELS[up];
    if (mac) return mac;
  }
  return MOD_LABELS[up] ?? k;
}
