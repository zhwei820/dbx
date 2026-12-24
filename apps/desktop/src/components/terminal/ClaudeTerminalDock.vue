<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { Bot, ChevronDown, FolderOpen, Maximize2, Minimize2, RefreshCw, RotateCcw, X } from "@lucide/vue";
import { Button } from "@/components/ui/button";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import ClaudeTerminalView from "./ClaudeTerminalView.vue";
import { useQueryStore } from "@/stores/queryStore";
import { useToast } from "@/composables/useToast";
import { useDockResize } from "@/composables/useDockResize";
import * as api from "@/lib/backend/api";
import {
  CLAUDE_DOCK_MAX_VIEWPORT_RATIO,
  CLAUDE_DOCK_MIN_HEIGHT_PX,
  closeClaudeTerminal,
  openClaudeTerminal,
  persistClaudeDockHeight,
  restartClaudeTerminal,
  restoreClaudeDockHeight,
  setClaudeDockMaximized,
  setClaudeDockVisible,
  useClaudeTerminalDock,
} from "@/lib/terminal/claudeTerminalDock";

const { t } = useI18n();
const { toast } = useToast();
const queryStore = useQueryStore();
const dock = useClaudeTerminalDock();

const dockRoot = ref<HTMLElement | null>(null);
const dockHeight = ref(restoreClaudeDockHeight(window.innerHeight));
watch(dockHeight, (height) => persistClaudeDockHeight(height));
const { startResize } = useDockResize({ dockHeight, minHeight: CLAUDE_DOCK_MIN_HEIGHT_PX, maxHeightRatio: CLAUDE_DOCK_MAX_VIEWPORT_RATIO, dockElement: () => dockRoot.value });

const views = new Map<string, InstanceType<typeof ClaudeTerminalView>>();
const contextDirs = ref<Record<string, string>>({});
const refreshing = ref(false);

const activeTab = computed(() => queryStore.tabs.find((tab) => tab.id === queryStore.activeTabId));
const activeSession = computed(() => dock.sessions.find((session) => session.tabId === activeTab.value?.id));
const canOpenForActiveTab = computed(() => !!activeTab.value && (activeTab.value.mode === "query" || activeTab.value.mode === "data"));

// Keyed by mount (tab + generation): on restart the outgoing view's null ref
// can arrive after the incoming view registered.
function viewKey(session: { tabId: string; generation: number }): string {
  return `${session.tabId}:${session.generation}`;
}

function activeView() {
  return activeSession.value ? views.get(viewKey(activeSession.value)) : undefined;
}

function setViewRef(key: string, element: unknown) {
  if (element) views.set(key, element as InstanceType<typeof ClaudeTerminalView>);
  else views.delete(key);
}

// A closed query tab takes its terminal (and the shell/claude process) with it.
watch(
  () => queryStore.tabs.map((tab) => tab.id),
  (ids) => {
    const alive = new Set(ids);
    for (const session of [...dock.sessions]) if (!alive.has(session.tabId)) closeClaudeTerminal(session.tabId);
  },
);

watch(
  () => dock.visible,
  async (visible) => {
    if (!visible) return;
    await nextTick();
    activeView()?.focus();
  },
);

async function refreshContext() {
  const session = activeSession.value;
  if (!session || refreshing.value) return;
  refreshing.value = true;
  try {
    await activeView()?.refreshContext();
    toast(t("claudeTerminal.contextRefreshed"));
  } catch (error) {
    toast(error instanceof Error ? error.message : String(error), 4000);
  } finally {
    refreshing.value = false;
  }
}

function revealContextDir() {
  const dir = activeSession.value && contextDirs.value[activeSession.value.tabId];
  if (dir) void api.revealPathInFileManager(dir).catch((error: unknown) => toast(String(error), 4000));
}
</script>

<template>
  <div
    v-show="dock.visible"
    ref="dockRoot"
    data-claude-terminal-dock
    class="relative z-10 flex shrink-0 flex-col overflow-hidden border-t bg-background"
    :style="{ height: dock.maximized ? `${CLAUDE_DOCK_MAX_VIEWPORT_RATIO * 100}vh` : `${dockHeight}px` }"
  >
    <div class="absolute inset-x-0 top-0 z-10 h-1.5 cursor-row-resize hover:bg-primary/30" @pointerdown="!dock.maximized && startResize($event)" />
    <div class="flex h-8 shrink-0 items-center gap-1 border-b bg-muted/30 pl-3 pr-2 text-xs">
      <Bot class="h-3.5 w-3.5 shrink-0 text-orange-500" />
      <span class="font-medium">Claude Code</span>
      <span v-if="activeTab" class="min-w-0 truncate text-muted-foreground">· {{ activeTab.title }}</span>
      <div class="ml-auto flex shrink-0 items-center gap-0.5">
        <template v-if="activeSession">
          <Tooltip>
            <TooltipTrigger as-child>
              <Button variant="ghost" size="icon" class="h-6 w-6" :disabled="refreshing" :aria-label="t('claudeTerminal.refreshContext')" @click="refreshContext">
                <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': refreshing }" />
              </Button>
            </TooltipTrigger>
            <TooltipContent>{{ t("claudeTerminal.refreshContextTooltip") }}</TooltipContent>
          </Tooltip>
          <Tooltip>
            <TooltipTrigger as-child>
              <Button variant="ghost" size="icon" class="h-6 w-6" :disabled="!contextDirs[activeSession.tabId]" :aria-label="t('claudeTerminal.revealContext')" @click="revealContextDir">
                <FolderOpen class="h-3.5 w-3.5" />
              </Button>
            </TooltipTrigger>
            <TooltipContent>{{ t("claudeTerminal.revealContext") }}</TooltipContent>
          </Tooltip>
          <Tooltip>
            <TooltipTrigger as-child>
              <Button variant="ghost" size="icon" class="h-6 w-6" :aria-label="t('claudeTerminal.restart')" @click="restartClaudeTerminal(activeSession.tabId)">
                <RotateCcw class="h-3.5 w-3.5" />
              </Button>
            </TooltipTrigger>
            <TooltipContent>{{ t("claudeTerminal.restart") }}</TooltipContent>
          </Tooltip>
          <Tooltip>
            <TooltipTrigger as-child>
              <Button variant="ghost" size="icon" class="h-6 w-6" :aria-label="t('claudeTerminal.close')" @click="closeClaudeTerminal(activeSession.tabId)">
                <X class="h-3.5 w-3.5" />
              </Button>
            </TooltipTrigger>
            <TooltipContent>{{ t("claudeTerminal.close") }}</TooltipContent>
          </Tooltip>
        </template>
        <Button variant="ghost" size="icon" class="h-6 w-6" :aria-label="dock.maximized ? t('claudeTerminal.restore') : t('claudeTerminal.maximize')" @click="setClaudeDockMaximized(!dock.maximized)">
          <Minimize2 v-if="dock.maximized" class="h-3.5 w-3.5" />
          <Maximize2 v-else class="h-3.5 w-3.5" />
        </Button>
        <Button variant="ghost" size="icon" class="h-6 w-6" :aria-label="t('claudeTerminal.hide')" @click="setClaudeDockVisible(false)">
          <ChevronDown class="h-3.5 w-3.5" />
        </Button>
      </div>
    </div>
    <div class="relative min-h-0 flex-1">
      <!-- v-show keeps every tab's terminal (and its scrollback) alive while switching tabs. -->
      <div v-for="session in dock.sessions" v-show="session.tabId === activeTab?.id" :key="viewKey(session)" class="absolute inset-0">
        <ClaudeTerminalView
          :ref="(element) => setViewRef(viewKey(session), element)"
          :tab-id="session.tabId"
          :active="dock.visible && session.tabId === activeTab?.id"
          @context-dir="contextDirs[session.tabId] = $event"
        />
      </div>
      <div v-if="!activeSession" class="flex h-full flex-col items-center justify-center gap-2 text-xs text-muted-foreground">
        <template v-if="canOpenForActiveTab">
          <span>{{ t("claudeTerminal.noSession") }}</span>
          <Button size="sm" variant="outline" class="h-7" @click="openClaudeTerminal(activeTab!.id)">
            <Bot class="mr-1 h-3.5 w-3.5 text-orange-500" />
            {{ t("claudeTerminal.openForTab") }}
          </Button>
        </template>
        <span v-else>{{ t("claudeTerminal.unsupportedTab") }}</span>
      </div>
    </div>
  </div>
</template>
