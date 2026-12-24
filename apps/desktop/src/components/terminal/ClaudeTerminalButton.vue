<script setup lang="ts">
import { computed } from "vue";
import { useI18n } from "vue-i18n";
import { Bot } from "@lucide/vue";
import { Button } from "@/components/ui/button";
import LightTooltip from "@/components/ui/LightTooltip.vue";
import { resolveWindowContext } from "@/lib/app/windowContext";
import { isTauriRuntime } from "@/lib/backend/tauriRuntime";
import { hasClaudeTerminalSession, toggleClaudeTerminal, useClaudeTerminalDock } from "@/lib/terminal/claudeTerminalDock";

const props = defineProps<{ tabId: string }>();

const { t } = useI18n();
const dock = useClaudeTerminalDock();
// App.vue mounts the dock only in the desktop main window.
const available = isTauriRuntime() && resolveWindowContext().kind !== "detached-tab";
const open = computed(() => dock.visible && hasClaudeTerminalSession(props.tabId));
</script>

<template>
  <LightTooltip v-if="available" :text="t('claudeTerminal.toolbarTooltip')" side="bottom" nowrap>
    <Button
      variant="ghost"
      size="icon"
      class="h-6 w-6 shrink-0"
      :class="open ? 'bg-orange-500/10 text-orange-600 hover:bg-orange-500/20 dark:text-orange-300' : 'text-orange-500/80 hover:bg-orange-500/10 hover:text-orange-600'"
      :aria-label="t('claudeTerminal.toolbarTooltip')"
      :aria-pressed="open"
      data-toolbar-claude-terminal
      @click="toggleClaudeTerminal(tabId)"
    >
      <Bot class="h-3.5 w-3.5" />
    </Button>
  </LightTooltip>
</template>
