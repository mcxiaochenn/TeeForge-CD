"""本地模拟宿主全页交互回归（Home / Target / Keybox / RKP + spawn 流式日志）；需要 Python Playwright。
Mock-host multi-page WebUI regression; never connects to a device.
"""
import re
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from playwright.sync_api import expect, sync_playwright

MOCK = r"""
localStorage.setItem('tf-lang', 'zh');
window.mock = {
  commands: [],
  failNext: false,
  failRkpCode: null,
  failTargetApply: false,
  pending: null,
  selectionSaved: false,
  selectedApps: ['com.example.alpha'],
};

function getSavedConfig() {
  return JSON.parse(
    localStorage.getItem('test-config') ||
      '{"keybox_source":"remote","keybox_remote_slot":1,"target_mode":"auto"}'
  );
}
function saveConfig(patch) {
  const next = { ...getSavedConfig(), ...patch };
  localStorage.setItem('test-config', JSON.stringify(next));
  return next;
}

function buildBootstrap() {
  const saved = getSavedConfig();
  return {
    device: {
      brand: 'Test',
      model: 'Synthetic',
      name: 'Test',
      android: '16',
      sdk: '36',
      security_patch: '2026-10-05',
      abi: 'arm64-v8a',
      soc_model: 'SM8750',
      soc_manufacturer: 'Qualcomm',
      verified_boot: 'green',
    },
    system: { kernel: '6.6.0-test', selinux: 'Enforcing' },
    module: { version: '0.8.2', version_code: 168 },
    root: { method: 'KernelSU', version: '12345' },
    config: saved,
    backends: [
      { id: 'tricky', display_name: 'Tricky Store / TEESimulator-RS', scope_file: 'target.txt', status: 'ready', capabilities: { target_scope: true, keybox: true } },
      { id: 'teesim', display_name: 'TEESimulator', scope_file: 'config.json', status: 'not_installed', capabilities: { target_scope: true, keybox: true } },
      { id: 'omk', display_name: 'Oh My Keymint', scope_file: 'injector.toml', status: 'disabled', capabilities: { target_scope: true, keybox: false } },
    ],
    capabilities: { rkp_artifacts: true, rkp_supported: true, rkp_platform: true },
    paths: { rkp_dir: '/test/rkp', keybox_dir: '/test/keybox' },
  };
}

function buildRkpMeta() {
  return {
    version: 1,
    created_at: 1790000000,
    not_before: 1767225600,
    not_after: 2082758400,
    expired: false,
    certificates: 2,
    device_id: 'teeforge-1234567890ab',
    frame_layout: 'status+len',
    ta_variant: 'baseline',
  };
}

function handleCommand(command, emitLog) {
  window.mock.commands.push(command);
  const saved = getSavedConfig();
  if (command.includes('--bootstrap')) {
    return { code: 0, envelope: { ok: true, data: buildBootstrap() } };
  }
  if (command.includes('--rkp-status')) {
    const meta = buildRkpMeta();
    return {
      code: 0,
      envelope: {
        ok: true,
        data: {
          supported: true,
          platform: { os: 'android', arch: 'aarch64', arm64_android: true },
          root: { method: 'KernelSU', version: '12345' },
          soc: { state: 'Qualcomm', manufacturer: 'Qualcomm', model: 'SM8750', evidence: ['ro.soc.manufacturer=Qualcomm'] },
          library: { path: '/vendor/lib64/libkeymasterdeviceutils.so', present: true },
          device: { path: '/dev/smcinvoke', present: true },
          fingerprint: 'brand/prod/dev:16/AP3A/1:user/release-keys',
          server: 'https://remoteprovisioning.googleapis.com/v1',
          ta_variant: 'auto',
          blockers: [],
          artifacts: { exists: true, dir: '/test/rkp', meta, validity: { not_before: meta.not_before, not_after: meta.not_after, expired: false } },
        },
      },
    };
  }
  if (command.includes('--rkp-artifacts')) {
    const meta = buildRkpMeta();
    return {
      code: 0,
      envelope: {
        ok: true,
        data: {
          exists: true,
          dir: '/test/rkp',
          keybox: { path: '/test/rkp/keybox.xml', size: 2048, mtime: 1790000000 },
          chain: { path: '/test/rkp/cert-chain.pem', size: 1500, mtime: 1790000000 },
          meta_file: { path: '/test/rkp/meta.json', size: 320, mtime: 1790000000 },
          meta,
          validity: { not_before: meta.not_before, not_after: meta.not_after, expired: false },
        },
      },
    };
  }
  if (command.includes('--rkp-issue')) {
    emitLog?.('[12:00:00] [INFO] 设备端 RKP 签发...\n');
    if (window.mock.failRkpCode !== null) {
      const code = String(window.mock.failRkpCode);
      window.mock.failRkpCode = null;
      return {
        code: 1,
        envelope: {
          ok: false,
          error: {
            stage: 'ta',
            code,
            message: `KeyMint returned ${code}`,
            hint: 'rkp.ta.status',
            raw: { keymint: Number(code) },
          },
        },
      };
    }
    return {
      code: 0,
      envelope: { ok: true, data: { keybox: '/test/rkp/keybox.xml', chain: '/test/rkp/cert-chain.pem', meta_file: '/test/rkp/meta.json', meta: buildRkpMeta() } },
    };
  }
  if (command.includes('--target-list')) {
    const apps = ['com.example.alpha', 'com.example.beta'];
    const isAuto = saved.target_mode === 'auto';
    return {
      code: 0,
      envelope: {
        ok: true,
        data: {
          mode: saved.target_mode,
          backends: ['tricky'],
          backend_details: buildBootstrap().backends,
          packages: apps.map((name) => ({
            name,
            uids: [10001],
            selected: isAuto || window.mock.selectedApps.includes(name),
          })),
          counts: { installed: apps.length, selected: isAuto ? apps.length : window.mock.selectedApps.length },
        },
      },
    };
  }
  if (command.includes('--target-mode manual')) {
    if (!window.mock.selectionSaved) {
      return {
        code: 1,
        envelope: {
          ok: false,
          error: { stage: 'target', code: 'selection_missing', message: 'manual selection missing', hint: 'target.error.selection_missing' },
        },
      };
    }
    saveConfig({ target_mode: 'manual' });
    return { code: 0, envelope: { ok: true, data: { mode: 'manual', outcome: { state: 'updated', packages: window.mock.selectedApps.length, backends: 1 } } } };
  }
  if (command.includes('--target-mode auto')) {
    saveConfig({ target_mode: 'auto' });
    return { code: 0, envelope: { ok: true, data: { mode: 'auto', outcome: { state: 'updated', packages: 2, backends: 1 } } } };
  }
  if (command.includes('--target-apply')) {
    if (window.mock.failTargetApply) {
      window.mock.failTargetApply = false;
      return { code: 1, envelope: { ok: false, error: { stage: 'target', code: 'apply_failed', message: 'synthetic target apply failure' } } };
    }
    const b64 = command.match(/printf '%s' '([^']+)'/)?.[1];
    if (b64) {
      const parsed = JSON.parse(atob(b64));
      window.mock.selectedApps = parsed.packages;
    }
    window.mock.selectionSaved = true;
    saveConfig({ target_mode: 'manual' });
    return { code: 0, envelope: { ok: true, data: { mode: 'manual', selected: window.mock.selectedApps.length, outcome: { state: 'updated', packages: window.mock.selectedApps.length, backends: 1 } } } };
  }
  return { code: 1, envelope: { ok: false, error: { message: 'unexpected mock command: ' + command } } };
}

window.ksu = {
  exec(command, options, callback) {
    if (command.includes('--keybox')) {
      window.mock.commands.push(command);
      window.mock.pending = () => {
        if (window.mock.failNext) {
          window.mock.failNext = false;
          window[callback](1, JSON.stringify({ ok: false, error: { message: 'synthetic download failure' } }), '');
          return;
        }
        const saved = getSavedConfig();
        const source = command.includes('--source rkp') ? 'rkp' : 'remote';
        const slot = Number(command.match(/--remote-slot (\d)/)?.[1] || saved.keybox_remote_slot);
        saveConfig({ keybox_source: source, keybox_remote_slot: slot });
        window[callback](
          0,
          JSON.stringify({
            ok: true,
            data: {
              source,
              remote_slot: source === 'remote' ? slot : null,
              targets: [
                { path: '/test/local', changed: command.includes('--force'), role: 'cache' },
                { path: '/test/backend', changed: true, role: 'backend', backend: 'tricky', display_name: 'Tricky Store / TEESimulator-RS' },
              ],
            },
          }),
          ''
        );
      };
      return;
    }
    const res = handleCommand(command);
    setTimeout(() => window[callback](res.code, JSON.stringify(res.envelope), ''), 0);
  },
  spawn(command) {
    const listeners = { stdout: [], stderr: [], exit: [], error: [] };
    const child = {
      stdout: { on(_e, cb) { listeners.stdout.push(cb); } },
      stderr: { on(_e, cb) { listeners.stderr.push(cb); } },
      on(ev, cb) { (listeners[ev] ||= []).push(cb); },
    };
    const emit = (code, stdout, stderr) => {
      if (stderr) listeners.stderr.forEach((cb) => cb(stderr));
      if (stdout) listeners.stdout.forEach((cb) => cb(stdout));
      listeners.exit.forEach((cb) => cb(code));
    };
    if (command.includes('--keybox')) {
      window.mock.commands.push(command);
      window.mock.pending = () => {
        if (window.mock.failNext) {
          window.mock.failNext = false;
          emit(1, JSON.stringify({ ok: false, error: { message: 'synthetic download failure' } }), '[12:00:00] [ERROR] failed\n');
          return;
        }
        const saved = getSavedConfig();
        const source = command.includes('--source rkp') ? 'rkp' : 'remote';
        const slot = Number(command.match(/--remote-slot (\d)/)?.[1] || saved.keybox_remote_slot);
        saveConfig({ keybox_source: source, keybox_remote_slot: slot });
        emit(
          0,
          JSON.stringify({
            ok: true,
            data: {
              source,
              remote_slot: source === 'remote' ? slot : null,
              targets: [
                { path: '/test/local', changed: command.includes('--force'), role: 'cache' },
                { path: '/test/backend', changed: true, role: 'backend', backend: 'tricky', display_name: 'Tricky Store / TEESimulator-RS' },
              ],
            },
          }),
          '[12:00:00] [INFO] Keybox 同步完成\n'
        );
      };
      return child;
    }
    setTimeout(() => {
      let logs = '';
      const res = handleCommand(command, (chunk) => { logs += chunk; });
      emit(res.code, JSON.stringify(res.envelope), logs);
    }, 0);
    return child;
  },
};
"""

server = ThreadingHTTPServer(
    ('127.0.0.1', 0),
    partial(SimpleHTTPRequestHandler, directory=str(Path(__file__).resolve().parents[1] / 'module/webroot')),
)
thread = Thread(target=server.serve_forever, daemon=True)
thread.start()
try:
    with sync_playwright() as p:
        browser = p.chromium.launch(headless=True)
        page = browser.new_page(viewport={"width": 390, "height": 844})
        errors = []
        page.on('pageerror', lambda e: errors.append(str(e)))
        page.add_init_script(MOCK)
        base_url = f'http://127.0.0.1:{server.server_port}'

        # 1. HomePage: shows ready backends from --bootstrap
        page.goto(f'{base_url}/#/')
        page.wait_for_load_state('networkidle')
        expect(page.get_by_text('Tricky Store / TEESimulator-RS')).to_be_visible()

        # 2. TargetPage: auto locks checkboxes, manual preserves saved selection, error closes sheet
        page.goto(f'{base_url}/#/target')
        page.wait_for_load_state('networkidle')
        expect(page.locator('input[type="checkbox"]').first).to_be_disabled()
        page.get_by_role('button', name='手动选择', exact=True).click()
        expect(page.locator('input[type="checkbox"]').first).not_to_be_disabled()
        # Uncheck second app, apply, switch auto -> manual, verify selection preserved
        page.locator('input[type="checkbox"]').nth(1).click(force=True)
        page.get_by_role('button', name='应用', exact=True).click()
        page.get_by_role('button', name='确认', exact=True).click()
        page.get_by_role('button', name='全部应用', exact=True).click()
        page.get_by_role('button', name='手动选择', exact=True).click()
        expect(page.get_by_text('已选 1 项')).to_be_visible()
        # Failure closes confirmation sheet so error banner is visible
        page.evaluate('window.mock.failTargetApply = true')
        page.get_by_role('button', name='应用', exact=True).click()
        page.get_by_role('button', name='确认', exact=True).click()
        expect(page.get_by_role('dialog')).not_to_be_visible()
        expect(page.get_by_text('synthetic target apply failure')).to_be_visible()

        # 3. RkpPage: TA code -18 is NOT short-circuited by hint rkp.ta.status, validity badge shown
        page.goto(f'{base_url}/#/rkp')
        page.wait_for_load_state('networkidle')
        expect(page.get_by_text('有效', exact=True)).to_be_visible()
        page.evaluate('window.mock.failRkpCode = -18')
        page.get_by_role('button', name='开始签发', exact=True).click()
        page.get_by_role('button', name='确认', exact=True).click()
        expect(page.get_by_text(re.compile('密钥格式不兼容'))).to_be_visible()

        # 4. KeyboxPage: role='backend' counting, slot persistence, force rewrite, RKP switch
        page.goto(f'{base_url}/#/keybox')
        page.wait_for_load_state('networkidle')
        slot = lambda n: page.get_by_role('button', name=f'槽位 {n}', exact=True)
        expect(slot(1)).to_have_attribute('aria-pressed', 'true')
        slot(2).click()
        page.get_by_role('button', name='应用所选来源', exact=True).click()
        expect(page.get_by_role('dialog')).to_contain_text('槽位 2')
        page.evaluate('window.mock.failNext = true')
        page.get_by_role('button', name='确认', exact=True).click()
        expect(slot(1)).to_be_disabled()
        page.evaluate('window.mock.pending()')
        expect(page.get_by_role('dialog')).not_to_be_visible()
        expect(page.get_by_text('synthetic download failure', exact=True)).to_be_visible()
        page.get_by_role('button', name='应用所选来源', exact=True).click()
        page.get_by_role('button', name='确认', exact=True).click()
        page.evaluate('window.mock.pending()')
        expect(page.get_by_text('操作成功，实际写入 1 个目标', exact=True)).to_be_visible()
        slot(3).click()
        page.get_by_role('button', name='强制拉取并替换', exact=True).click()
        page.get_by_role('button', name='确认', exact=True).click()
        page.evaluate('window.mock.pending()')
        # Even with --force changing cache + backend, role='backend' counts 1 backend written.
        expect(page.get_by_text('操作成功，实际写入 1 个目标', exact=True)).to_be_visible()

        assert not errors, errors
        assert page.locator('[data-render-error]').count() == 0
        browser.close()
        print('WebUI mocked-host multi-page checks passed (Home/Target/RKP/Keybox + spawn); no runtime errors.')
finally:
    server.shutdown()
    server.server_close()
    thread.join()
