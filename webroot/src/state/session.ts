/** 会话状态：首屏数据只取一次，页面之间共享；失败允许重试 [Shared session state] */

import { reactive } from 'vue';
import { api, formatApiError, type Bootstrap } from '../lib/api';

export const session = reactive({
  loading: false,
  loaded: false,
  error: '',
  data: null as Bootstrap | null,
});

let inflight: Promise<void> | null = null;

export async function loadSession(force = false): Promise<void> {
  if (session.loading && inflight) return inflight;
  if (session.loaded && !force) return;
  session.loading = true;
  session.error = '';
  inflight = (async () => {
    try {
      session.data = await api.bootstrap();
      session.loaded = true;
    } catch (error) {
      session.error = formatApiError(error);
      // 失败不锁死 loaded=true，便于重试恢复。
      session.loaded = false;
    } finally {
      session.loading = false;
      inflight = null;
    }
  })();
  return inflight;
}

export function refreshSession(): Promise<void> {
  return loadSession(true);
}
