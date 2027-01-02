/**
 * 命令封装 [Command wrappers]
 *
 * 所有后端调用都走 `--json`，统一解析 `{ok,data}` / `{ok,error}`。
 * 前端不拼业务逻辑，只做参数、契约类型与错误搬运。
 */

import { hasKey, t } from './i18n';
import {
  CONFIG,
  DATA_DIR,
  MODDIR,
  TEEFORGE,
  exec,
  hasHost,
  spawn,
} from './ksu';

const STREAM_IDLE_TIMEOUT_MS = 120_000;
/** `callStream` 回退到一次性 `exec` 时的长命令超时，避免弱网 Keybox/RKP 被 60s 默认超时误杀。 */
const LONG_EXEC_TIMEOUT_MS = 180_000;
const KEYBOX_EXEC_TIMEOUT_MS = 120_000;
const RKP_EXEC_TIMEOUT_MS = 180_000;
const TARGET_WRITE_TIMEOUT_MS = 90_000;

export interface ApiErrorPayload {
  stage?: string;
  code?: string;
  message?: string;
  hint?: string;
  raw?: unknown;
}

export class ApiError extends Error {
  stage?: string;
  code?: string;
  hint?: string;
  raw?: unknown;

  constructor(payload: ApiErrorPayload, fallback = 'command failed') {
    super(payload.message || fallback);
    this.name = 'ApiError';
    this.stage = payload.stage;
    this.code = payload.code;
    this.hint = payload.hint;
    this.raw = payload.raw;
  }
}

/** 统一将异常（含 `ApiError.hint` 与 `bridge-unavailable`）转成用户可读本地化错误文案。 */
export function formatApiError(failure: unknown): string {
  if (failure instanceof ApiError) {
    if (failure.hint && hasKey(failure.hint)) return t(failure.hint);
    if (failure.message === 'bridge-unavailable') return t('common.bridgeUnavailable');
    return failure.message;
  }
  const message = failure instanceof Error ? failure.message : String(failure);
  if (message === 'bridge-unavailable') return t('common.bridgeUnavailable');
  return message;
}

interface Envelope<T> {
  ok: boolean;
  data?: T;
  error?: ApiErrorPayload;
}

function command(args: string): string {
  return `${TEEFORGE} --config ${CONFIG} ${args} --json`;
}

function parseEnvelope<T>(stdout: string, exitCode: number): T {
  const text = stdout.trim();
  const start = text.indexOf('{');
  const end = text.lastIndexOf('}');
  if (start < 0 || end <= start) {
    throw new ApiError(
      { message: text || `命令无输出 [no output], exit ${exitCode}` },
      'invalid response',
    );
  }
  let envelope: Envelope<T>;
  try {
    envelope = JSON.parse(text.slice(start, end + 1)) as Envelope<T>;
  } catch {
    throw new ApiError({ message: text.slice(0, 400) }, 'invalid JSON');
  }
  if (!envelope.ok) {
    throw new ApiError(envelope.error ?? { message: 'unknown error' });
  }
  return envelope.data as T;
}

/** 一次性执行，等待结果；长命令可显式传入更长超时。 */
export async function call<T>(args: string, timeoutMs?: number): Promise<T> {
  if (!hasHost()) {
    throw new ApiError({ message: 'bridge-unavailable', hint: 'common.bridgeUnavailable' });
  }
  const result = await exec(command(args), JSON.stringify({ cwd: MODDIR }), timeoutMs);
  return parseEnvelope<T>(result.stdout, result.code);
}

/**
 * 流式执行：stderr 是进度日志，stdout 最后输出 JSON 信封。
 * 宿主没有 spawn 时退回一次性执行并使用长命令超时；同时设置空闲超时，避免宿主强杀子进程后永久卡在 busy 态。
 */
export async function callStream<T>(
  args: string,
  onLog?: (chunk: string) => void,
  fallbackTimeoutMs = LONG_EXEC_TIMEOUT_MS,
): Promise<T> {
  if (!hasHost()) {
    throw new ApiError({ message: 'bridge-unavailable', hint: 'common.bridgeUnavailable' });
  }
  const child = spawn(command(args));
  if (!child) return call<T>(args, fallbackTimeoutMs);

  return new Promise<T>((resolve, reject) => {
    let stdout = '';
    let settled = false;
    let idleTimer: number | undefined;
    const resetTimer = () => {
      if (idleTimer !== undefined) window.clearTimeout(idleTimer);
      idleTimer = window.setTimeout(() => {
        if (settled) return;
        settled = true;
        reject(new ApiError({ message: `流式命令超时无响应 [stream timed out after ${STREAM_IDLE_TIMEOUT_MS / 1000}s]` }));
      }, STREAM_IDLE_TIMEOUT_MS);
    };
    const clearTimer = () => {
      if (idleTimer !== undefined) window.clearTimeout(idleTimer);
      idleTimer = undefined;
    };
    resetTimer();

    child.stdout.on('data', (chunk) => {
      resetTimer();
      stdout += chunk;
    });
    child.stderr.on('data', (chunk) => {
      resetTimer();
      onLog?.(chunk);
    });
    child.on('exit', (code) => {
      if (settled) return;
      settled = true;
      clearTimer();
      try {
        resolve(parseEnvelope<T>(stdout, code));
      } catch (error) {
        reject(error);
      }
    });
    child.on('error', (error) => {
      if (settled) return;
      settled = true;
      clearTimer();
      reject(new ApiError({ message: String(error) }));
    });
  });
}

// ---------------------------------------------------------------- 数据类型

export interface BackendDetail {
  id: string;
  display_name: string;
  scope_file: string;
  status: 'ready' | 'not_installed' | 'disabled' | 'uninitialized' | 'broken';
  capabilities: { target_scope: boolean; keybox: boolean };
  path?: string;
  file_exists?: boolean;
  reason?: string;
  hint?: string;
}

export interface Bootstrap {
  device: {
    brand: string;
    model: string;
    name: string;
    android: string;
    sdk: string;
    security_patch: string;
    abi: string;
    soc_model: string;
    soc_manufacturer: string;
    verified_boot: string;
  };
  system: { kernel: string; selinux: string };
  module: { version: string; version_code: number };
  root: { method: string; version: string };
  config: {
    keybox_source: 'remote' | 'rkp';
    keybox_remote_slot: 1 | 2 | 3;
    target_mode: 'auto' | 'manual';
  };
  backends?: BackendDetail[];
  capabilities: { rkp_platform: boolean; rkp_supported: boolean; rkp_artifacts: boolean };
  paths: { rkp_dir: string; keybox_dir: string };
}

export interface TargetList {
  mode: 'auto' | 'manual';
  backends: string[];
  backend_details?: BackendDetail[];
  packages: { name: string; uids: number[]; selected: boolean }[];
  counts: { installed: number; selected: number };
}

export interface OutcomeDetail {
  id: string;
  display_name: string;
  path: string;
  changed: boolean;
}

export interface OutcomeResult {
  state: string;
  reason?: string;
  packages?: number;
  backends?: number;
  details?: OutcomeDetail[];
}

export interface ApplyResult {
  mode: string;
  selected: number;
  outcome: OutcomeResult;
  selection?: string;
}

export interface ModeResult {
  mode: string;
  outcome: OutcomeResult;
}

export type RkpState = 'Qualcomm' | 'Other' | 'Unknown' | 'Conflicting';

export interface CertValidity {
  not_before: number;
  not_after: number;
  expired: boolean;
}

export interface RkpMeta {
  version?: number;
  created_at?: number;
  not_before?: number;
  not_after?: number;
  expired?: boolean;
  fingerprint?: string;
  device_id?: string;
  certificates?: number;
  protocol?: string;
  frame_layout?: string;
  ta_variant?: string;
  duration_ms?: number;
  ta_status?: number;
  tool_version?: string;
  sha256?: string;
}

export interface RkpStatus {
  supported: boolean;
  platform: { os: string; arch: string; arm64_android: boolean };
  root: { method: string; version: string };
  soc: { state: RkpState; manufacturer: string; model: string; evidence: string[] };
  library: { path: string; present: boolean };
  device: { path: string; present: boolean };
  fingerprint: string;
  server: string;
  ta_variant?: string;
  blockers: { id: string; detail: string }[];
  artifacts: {
    exists: boolean;
    dir: string;
    meta: RkpMeta | null;
    validity?: CertValidity | null;
  };
}

export interface RkpArtifacts {
  exists: boolean;
  dir: string;
  keybox: { path: string; size: number; mtime: number | null } | null;
  chain: { path: string; size: number; mtime: number | null } | null;
  meta_file: { path: string; size: number; mtime: number | null } | null;
  meta: RkpMeta | null;
  validity?: CertValidity | null;
}

export interface RkpIssueResult {
  keybox: string;
  chain: string;
  meta_file: string;
  meta: RkpMeta | null;
}

export interface KeyboxTarget {
  path: string;
  changed: boolean;
  role?: 'cache' | 'backend';
  backend?: string;
  display_name?: string;
}

export interface KeyboxReport {
  source: string;
  remote_slot: 1 | 2 | 3 | null;
  targets: KeyboxTarget[];
}

// ---------------------------------------------------------------- 具体命令

let stagingSeq = 0;
// 24 KiB（4 的倍数），远低于 Linux 单参数 MAX_ARG_STRLEN（128 KiB）。
const BASE64_CHUNK_SIZE = 24_000;

function toBase64Utf8(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let binary = '';
  const step = 0x8000;
  for (let i = 0; i < bytes.length; i += step) {
    binary += String.fromCharCode(...bytes.subarray(i, i + step));
  }
  return btoa(binary);
}

export const api = {
  bootstrap: () => call<Bootstrap>('--bootstrap'),

  targetList: () => call<TargetList>('--target-list'),
  targetMode: (mode: 'auto' | 'manual') =>
    call<ModeResult>(`--target-mode ${mode}`, TARGET_WRITE_TIMEOUT_MS),

  rkpStatus: () => call<RkpStatus>('--rkp-status'),
  rkpIssue: (onLog?: (chunk: string) => void) =>
    callStream<RkpIssueResult>('--rkp-issue', onLog, RKP_EXEC_TIMEOUT_MS),
  rkpArtifacts: () => call<RkpArtifacts>('--rkp-artifacts'),
  rkpDelete: () => call<{ deleted: boolean; freed_bytes: number }>('--rkp-delete'),

  keybox: (
    source: 'remote' | 'rkp',
    slot: 1 | 2 | 3,
    force: boolean,
    onLog?: (chunk: string) => void,
  ) =>
    callStream<KeyboxReport>(
      `--keybox --source ${source} --save-selection${source === 'remote' ? ` --remote-slot ${slot}${force ? ' --force' : ''}` : ''}`,
      onLog,
      KEYBOX_EXEC_TIMEOUT_MS,
    ),

  /**
   * 手动选择集合：不直接覆写正式 target-selection.json，避免校验或写入失败破坏旧配置；
   * 小负载直接走 stdin，大负载分块写入临时文件后通过 stdin 传给 `--target-apply -` 并清理。
   */
  async targetApply(packages: string[]): Promise<ApplyResult> {
    if (!hasHost()) {
      throw new ApiError({ message: 'bridge-unavailable', hint: 'common.bridgeUnavailable' });
    }
    const payload = JSON.stringify({ version: 1, packages }, null, 0);
    const encoded = toBase64Utf8(payload);
    const applyCmd = command('--target-apply -');
    const execOptions = JSON.stringify({ cwd: MODDIR });

    if (encoded.length <= BASE64_CHUNK_SIZE) {
      const result = await exec(
        `printf '%s' '${encoded}' | base64 -d | ${applyCmd}`,
        execOptions,
        TARGET_WRITE_TIMEOUT_MS,
      );
      return parseEnvelope<ApplyResult>(result.stdout, result.code);
    }

    const tmp = `${DATA_DIR}/.target-selection.${Date.now()}.${++stagingSeq}.b64`;
    try {
      const init = await exec(`mkdir -p '${DATA_DIR}' && : > '${tmp}'`, execOptions);
      if (init.code !== 0) {
        throw new ApiError({ message: init.stderr || '无法创建临时选择文件 [cannot create staging selection]' });
      }
      for (let offset = 0; offset < encoded.length; offset += BASE64_CHUNK_SIZE) {
        const chunk = encoded.slice(offset, offset + BASE64_CHUNK_SIZE);
        const append = await exec(`printf '%s' '${chunk}' >> '${tmp}'`, execOptions);
        if (append.code !== 0) {
          throw new ApiError({ message: append.stderr || '无法写入临时选择文件 [cannot write staging selection]' });
        }
      }
      const result = await exec(
        `base64 -d < '${tmp}' | ${applyCmd}`,
        execOptions,
        TARGET_WRITE_TIMEOUT_MS,
      );
      return parseEnvelope<ApplyResult>(result.stdout, result.code);
    } finally {
      await exec(`rm -f '${tmp}'`, execOptions).catch(() => {});
    }
  },
};
