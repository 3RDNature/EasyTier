<script setup lang="ts">
import { Button, Checkbox, InputText } from 'primevue'
import { shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { normalizeZoneRoute, type ZoneRouteRule } from '../types/network'

const { t } = useI18n()
const rules = defineModel<ZoneRouteRule[]>({ required: true })
withDefaults(defineProps<{ idPrefix?: string }>(), { idPrefix: 'zone_route' })

// Preserve separators while typing, but keep the model ready to save even before blur.
// Replacing the relay list (e.g. resetting the form) invalidates the draft.
const draft = shallowRef<{ relays: string[], text: string }>()
function updateRelays(rule: ZoneRouteRule, text = '') {
  rule.relays = text.split(',').map(name => name.trim()).filter(Boolean)
  draft.value = { relays: rule.relays, text }
}
</script>

<template>
  <div class="flex flex-col gap-2">
    <div class="flex items-center">
      <label>{{ t('zone_routes') }}</label>
      <span class="pi pi-question-circle ml-2 self-center" v-tooltip="t('zone_routes_help')"></span>
    </div>
    <div v-for="(rule, index) in rules" :key="index"
      class="flex flex-col gap-2 rounded border border-surface-200 dark:border-surface-700 p-3">
      <div class="flex flex-row gap-2 flex-wrap items-end">
        <div class="flex flex-col gap-1 basis-3/12 grow">
          <label :for="`${idPrefix}_from_${index}`">{{ t('zone_route_from') }}</label>
          <InputText :id="`${idPrefix}_from_${index}`" v-model="rule.from" placeholder="cn" />
        </div>
        <div class="flex flex-col gap-1 basis-3/12 grow">
          <label :for="`${idPrefix}_to_${index}`">{{ t('zone_route_to') }}</label>
          <InputText :id="`${idPrefix}_to_${index}`" v-model="rule.to" placeholder="hk" />
        </div>
        <div class="flex flex-col gap-1 basis-5/12 grow">
          <label :for="`${idPrefix}_relays_${index}`">{{ t('zone_route_relays') }}</label>
          <InputText :id="`${idPrefix}_relays_${index}`"
            :model-value="draft && draft.relays === rule.relays ? draft.text : rule.relays.join(', ')"
            @update:model-value="updateRelays(rule, $event)" @blur="draft = undefined"
            placeholder="opt-hk-1, opt-hk-2" />
        </div>
        <Button icon="pi pi-trash" :aria-label="t('web.common.delete')" severity="danger" text rounded
          @click="rules.splice(index, 1)" />
      </div>
      <div class="flex flex-row gap-6 flex-wrap items-center">
        <div class="flex items-center gap-2">
          <Checkbox :input-id="`${idPrefix}_bidir_${index}`" v-model="rule.bidirectional" binary />
          <label :for="`${idPrefix}_bidir_${index}`">{{ t('zone_route_bidirectional') }}</label>
        </div>
        <div class="flex items-center gap-2">
          <Checkbox :input-id="`${idPrefix}_strict_${index}`" v-model="rule.strict" binary />
          <label :for="`${idPrefix}_strict_${index}`">{{ t('zone_route_strict') }}</label>
        </div>
      </div>
    </div>
    <div>
      <Button icon="pi pi-plus" :label="t('zone_route_add')" severity="success" size="small"
        @click="rules.push(normalizeZoneRoute({}))" />
    </div>
  </div>
</template>
