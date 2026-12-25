<script setup lang="ts">
import { computed, ref } from "vue";
import { useI18n } from "vue-i18n";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import PasswordInput from "@/components/ui/PasswordInput.vue";
import * as api from "@/lib/backend/api";

// Metabase signs in through the browser (the token set JSON lands in `password`);
// Superset uses a plain username/password. Both keep the optional BI-tool
// database id in `external_config.databaseId` (empty = list every database).
const props = defineProps<{ dbType: "metabase" | "superset"; isDesktop: boolean }>();
const host = defineModel<string>("host", { required: true });
const username = defineModel<string>("username", { required: true });
const password = defineModel<string>("password", { required: true });
const externalConfig = defineModel<unknown>("externalConfig");
const { t } = useI18n();

const signingIn = ref(false);
const signInError = ref("");

const databaseId = computed({
  get: () => {
    const config = externalConfig.value;
    const value = config && typeof config === "object" ? (config as Record<string, unknown>).databaseId : undefined;
    return value === undefined || value === null ? "" : String(value);
  },
  set: (value: string) => {
    const base = externalConfig.value && typeof externalConfig.value === "object" ? { ...(externalConfig.value as Record<string, unknown>) } : {};
    const trimmed = value.trim();
    if (trimmed) base.databaseId = /^\d+$/.test(trimmed) ? Number(trimmed) : trimmed;
    else delete base.databaseId;
    externalConfig.value = Object.keys(base).length > 0 ? base : undefined;
  },
});

const metabaseSignedIn = computed(() => props.dbType === "metabase" && password.value.trim().startsWith("{"));

async function signInMetabase() {
  signInError.value = "";
  signingIn.value = true;
  try {
    password.value = await api.metabaseOauthBrowserAuthorize(host.value);
  } catch (error) {
    signInError.value = error instanceof Error ? error.message : String(error);
  } finally {
    signingIn.value = false;
  }
}
</script>

<template>
  <div class="grid grid-cols-4 items-center gap-4">
    <Label class="justify-self-start text-left">{{ t("connection.biSiteUrl") }}</Label>
    <Input v-model="host" class="col-span-3" :placeholder="dbType === 'metabase' ? 'https://metabase.example.com' : 'https://superset.example.com'" />
  </div>

  <template v-if="dbType === 'superset'">
    <div class="grid grid-cols-4 items-center gap-4">
      <Label class="justify-self-start text-left">{{ t("connection.user") }}</Label>
      <Input v-model="username" class="col-span-3" autocomplete="off" />
    </div>
    <div class="grid grid-cols-4 items-center gap-4">
      <Label class="justify-self-start text-left">{{ t("connection.password") }}</Label>
      <PasswordInput v-model="password" class="col-span-3" />
    </div>
  </template>

  <div class="grid grid-cols-4 items-center gap-4">
    <Label class="justify-self-start text-left">{{ t("connection.biDatabaseId") }}</Label>
    <Input v-model="databaseId" class="col-span-3" inputmode="numeric" :placeholder="t('connection.biDatabaseIdOptional')" />
  </div>
  <div class="grid grid-cols-4 items-start gap-4">
    <span />
    <p class="col-span-3 text-xs text-muted-foreground">{{ dbType === "metabase" ? t("connection.metabaseDatabaseIdHint") : t("connection.supersetDatabaseIdHint") }}</p>
  </div>

  <div v-if="dbType === 'metabase'" class="grid grid-cols-4 items-center gap-4">
    <span />
    <div class="col-span-3 flex items-center gap-3">
      <Button type="button" size="sm" variant="outline" :disabled="signingIn || !host.trim() || !isDesktop" @click="signInMetabase">
        {{ signingIn ? t("connection.metabaseSigningIn") : t("connection.metabaseSignIn") }}
      </Button>
      <span class="text-xs" :class="metabaseSignedIn ? 'text-emerald-600' : 'text-muted-foreground'">
        {{ metabaseSignedIn ? t("connection.metabaseSignedIn") : t("connection.metabaseNotSignedIn") }}
      </span>
    </div>
  </div>
  <div v-if="signInError" class="grid grid-cols-4 items-start gap-4">
    <span />
    <p class="col-span-3 break-all text-xs text-destructive">{{ signInError }}</p>
  </div>

  <div class="grid grid-cols-4 items-start gap-4">
    <span />
    <p class="col-span-3 text-xs text-muted-foreground">{{ t("connection.biReadOnlyHint") }}</p>
  </div>
</template>
