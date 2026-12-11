import type { KeyBinding } from "@codemirror/view";

/**
 * #14623: `searchKeymap` 内置的 `Mod-f` = `openSearchPanel` 会遮蔽用户可配置的 Find 快捷键——
 * 清空 Find 后编辑器仍会打开搜索面板并吞掉事件，全局 Focus search 无法触发。
 * `Mod-d`（selectNextOccurrence）有意保留 stock 行为。
 */
export function searchKeymapWithoutFind(searchKeymap: readonly KeyBinding[]): KeyBinding[] {
  return searchKeymap.filter((binding) => binding.key !== "Mod-f");
}
