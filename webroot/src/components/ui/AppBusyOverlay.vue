<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref, watch } from 'vue';

import { t } from '../../lib/i18n';

const props = withDefaults(defineProps<{ open: boolean; label?: string; log?: string }>(), {
  label: '',
  log: '',
});

/**
 * 等待浮层 [Busy overlay]
 *
 * 只在命令确实要跑一会儿时出现：350ms 内结束的操作不弹，避免闪一下反而更像卡顿。
 * 计时器每秒递增，同时内嵌流式日志尾部预览，运行期间即可实时看到进度而不再被遮挡。
 */
const SHOW_DELAY = 350;

const visible = ref(false);
const seconds = ref(0);
const logBox = ref<HTMLElement | null>(null);
let showTimer: number | undefined;
let tickTimer: number | undefined;

function clearTimers() {
  if (showTimer !== undefined) window.clearTimeout(showTimer);
  if (tickTimer !== undefined) window.clearInterval(tickTimer);
  showTimer = undefined;
  tickTimer = undefined;
}

watch(
  () => props.open,
  (open) => {
    clearTimers();
    if (!open) {
      visible.value = false;
      return;
    }
    seconds.value = 0;
    showTimer = window.setTimeout(() => {
      visible.value = true;
      tickTimer = window.setInterval(() => {
        seconds.value += 1;
      }, 1000);
    }, SHOW_DELAY);
  },
  { immediate: true },
);

watch(
  () => props.log,
  async () => {
    if (!visible.value || !props.log) return;
    await nextTick();
    if (logBox.value) {
      logBox.value.scrollTop = logBox.value.scrollHeight;
    }
  },
);

onBeforeUnmount(clearTimers);
</script>

<template>
  <Teleport to="body">
    <transition name="busy">
      <div
        v-if="visible"
        class="fixed inset-0 z-[60] flex items-center justify-center bg-black/30 px-6"
        role="dialog"
        aria-modal="true"
        :aria-label="props.label || t('common.working')"
      >
        <div
          class="w-full rounded-card bg-surface px-5 py-6 text-center shadow-sheet"
          :class="props.log ? 'max-w-[360px]' : 'max-w-[300px]'"
        >
          <span
            class="mx-auto block h-9 w-9 animate-spin rounded-full border-[3px] border-accent-soft border-t-accent"
            aria-hidden="true"
          />
          <p class="mt-4 text-sm font-semibold leading-relaxed" role="status" aria-live="polite">
            {{ props.label || t('common.working') }}
          </p>
          <p class="mt-1 font-mono text-[11px] text-faint" aria-hidden="true">
            {{ t('common.busy.elapsed', { n: seconds }) }}
          </p>
          <pre
            v-if="props.log"
            ref="logBox"
            class="mt-3 max-h-36 overflow-y-auto rounded-tile border border-line bg-sunken p-2.5 text-left font-mono text-[10px] leading-relaxed text-muted"
            >{{ props.log }}</pre
          >
          <p class="mt-3 text-[11px] leading-relaxed text-muted">{{ t('common.busy.hint') }}</p>
        </div>
      </div>
    </transition>
  </Teleport>
</template>
