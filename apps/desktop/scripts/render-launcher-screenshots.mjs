#!/usr/bin/env node
/**
 * Renders reproducible 2x Retina screenshots of the real AnyRemote `<Launcher>`
 * component directly from `apps/desktop` using Vite + isolated headless
 * Chromium/Edge over Chrome DevTools Protocol (zero extra npm dependencies).
 *
 * Usage:
 *   pnpm --dir apps/desktop run screenshots
 *   pnpm --dir apps/desktop run screenshots -- --only en-dark,zh-dark
 *   pnpm --dir apps/desktop run screenshots -- --out ../../docs/assets
 */

import { spawn } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createServer } from 'vite';

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const desktopDir = path.resolve(scriptDir, '..');
const defaultOutDir = path.resolve(desktopDir, '..', '..', 'docs', 'assets');

const VIEWPORT_WIDTH = 872;
const VIEWPORT_HEIGHT = 576;
const DEVICE_SCALE_FACTOR = 2;

const VARIANTS = [
  { id: 'en-light', lang: 'en', theme: 'light', file: 'launcher-en-light.png' },
  { id: 'en-dark', lang: 'en', theme: 'dark', file: 'launcher-en-dark.png' },
  {
    id: 'zh-light',
    lang: 'zh-CN',
    theme: 'light',
    file: 'launcher-zh-light.png',
  },
  { id: 'zh-dark', lang: 'zh-CN', theme: 'dark', file: 'launcher-zh-dark.png' },
];

function parseArgs(argv) {
  let outDir = defaultOutDir;
  let only = null;
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--out' && argv[i + 1]) {
      outDir = path.resolve(process.cwd(), argv[i + 1]);
      i += 1;
    } else if (arg === '--only' && argv[i + 1]) {
      only = new Set(
        argv[i + 1]
          .split(',')
          .map((item) => item.trim())
          .filter(Boolean),
      );
      i += 1;
    }
  }
  return { outDir, only };
}

function findBrowserExecutable() {
  const candidates = [
    process.env.CHROME_PATH,
    process.env.EDGE_PATH,
    'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe',
    'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
    'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge',
    '/usr/bin/google-chrome',
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
    '/usr/bin/microsoft-edge',
  ].filter(Boolean);

  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }
  throw new Error(
    'Could not locate Chrome or Edge. Set CHROME_PATH to a Chromium-based browser executable.',
  );
}

async function launchHeadlessBrowser(executablePath) {
  const userDataDir = mkdtempSync(path.join(tmpdir(), 'anyremote-shot-'));
  const proc = spawn(
    executablePath,
    [
      '--headless=new',
      '--disable-gpu',
      '--hide-scrollbars',
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-background-networking',
      '--disable-extensions',
      '--disable-sync',
      '--metrics-recording-only',
      '--remote-debugging-address=127.0.0.1',
      '--remote-debugging-port=0',
      `--user-data-dir=${userDataDir}`,
      'about:blank',
    ],
    { stdio: ['ignore', 'pipe', 'pipe'] },
  );

  const wsEndpoint = await new Promise((resolve, reject) => {
    let stderr = '';
    const timer = setTimeout(() => {
      reject(new Error(`Timed out starting headless browser.\n${stderr}`));
    }, 15_000);

    const onData = (chunk) => {
      stderr += chunk.toString('utf8');
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    };

    proc.stderr.on('data', onData);
    proc.once('exit', (code) => {
      clearTimeout(timer);
      reject(
        new Error(`Headless browser exited early (code=${code}).\n${stderr}`),
      );
    });
  });

  const debugOrigin = wsEndpoint
    .replace(/^ws:/, 'http:')
    .replace(/\/devtools\/.*$/, '');

  async function close() {
    if (!proc.killed) {
      proc.kill();
      await new Promise((resolve) => {
        proc.once('exit', resolve);
        setTimeout(resolve, 2_000);
      });
    }
    try {
      rmSync(userDataDir, { recursive: true, force: true });
    } catch {
      // Best-effort cleanup on Windows where locks clear shortly after exit.
    }
  }

  return { debugOrigin, close };
}

class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.waiters = new Map();

    ws.addEventListener('message', (event) => {
      const msg = JSON.parse(String(event.data));
      if (typeof msg.id === 'number') {
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id);
        if (msg.error) {
          entry.reject(
            new Error(
              `CDP ${entry.method}: ${msg.error.message ?? JSON.stringify(msg.error)}`,
            ),
          );
        } else {
          entry.resolve(msg.result);
        }
      } else if (msg.method) {
        const list = this.waiters.get(msg.method);
        if (list && list.length > 0) {
          this.waiters.delete(msg.method);
          for (const resolve of list) resolve(msg.params);
        }
      }
    });
  }

  static async connect(wsUrl) {
    const ws = new WebSocket(wsUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener('open', resolve, { once: true });
      ws.addEventListener(
        'error',
        () => reject(new Error(`Failed to open CDP WebSocket: ${wsUrl}`)),
        { once: true },
      );
    });
    return new CdpClient(ws);
  }

  send(method, params = {}) {
    const id = this.nextId;
    this.nextId += 1;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { method, resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  once(eventName, timeoutMs = 15_000) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        reject(new Error(`Timed out waiting for CDP event ${eventName}`));
      }, timeoutMs);
      const wrapped = (params) => {
        clearTimeout(timer);
        resolve(params);
      };
      const existing = this.waiters.get(eventName) ?? [];
      existing.push(wrapped);
      this.waiters.set(eventName, existing);
    });
  }

  close() {
    this.ws.close();
  }
}

async function waitForLauncherReady(cdp) {
  const { result, exceptionDetails } = await cdp.send('Runtime.evaluate', {
    awaitPromise: true,
    returnByValue: true,
    expression: `(async () => {
      const deadline = Date.now() + 10000;
      while (Date.now() < deadline) {
        const launcher = document.querySelector('.launcher');
        const thumb = document.querySelector('.window-thumbnail[data-state="ready"] img');
        const imgs = Array.from(document.querySelectorAll('.launcher img'));
        const allDecoded =
          imgs.length > 0 && imgs.every((img) => img.complete && img.naturalWidth > 0);
        if (launcher && thumb && allDecoded) {
          break;
        }
        await new Promise((r) => setTimeout(r, 40));
      }
      if (document.fonts && document.fonts.ready) {
        await document.fonts.ready;
      }
      const launcher = document.querySelector('.launcher');
      if (!launcher) {
        throw new Error('Launcher root did not mount');
      }
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
      const rect = launcher.getBoundingClientRect();
      return {
        width: Math.round(rect.width),
        height: Math.round(rect.height),
        imgCount: document.querySelectorAll('.launcher img').length,
      };
    })()`,
  });
  if (exceptionDetails) {
    throw new Error(
      `Page readiness script failed: ${exceptionDetails.text ?? JSON.stringify(exceptionDetails)}`,
    );
  }
  return result.value;
}

async function captureVariant(debugOrigin, baseUrl, variant, outPath) {
  const targetRes = await fetch(`${debugOrigin}/json/new?about:blank`, {
    method: 'PUT',
  });
  const target = await targetRes.json();
  const cdp = await CdpClient.connect(target.webSocketDebuggerUrl);
  try {
    await cdp.send('Page.enable');
    await cdp.send('Runtime.enable');
    await cdp.send('Emulation.setDeviceMetricsOverride', {
      width: VIEWPORT_WIDTH,
      height: VIEWPORT_HEIGHT,
      deviceScaleFactor: DEVICE_SCALE_FACTOR,
      mobile: false,
    });
    await cdp.send('Emulation.setEmulatedMedia', {
      features: [
        { name: 'prefers-color-scheme', value: variant.theme },
        { name: 'prefers-reduced-motion', value: 'reduce' },
      ],
    });
    await cdp.send('Emulation.setDefaultBackgroundColorOverride', {
      color: { r: 0, g: 0, b: 0, a: 0 },
    });

    const url = `${baseUrl}/?showcase=1&lang=${encodeURIComponent(variant.lang)}&theme=${variant.theme}&frame=transparent&capture=1`;
    const loaded = cdp.once('Page.loadEventFired');
    await cdp.send('Page.navigate', { url });
    await loaded;

    const metrics = await waitForLauncherReady(cdp);
    const { data } = await cdp.send('Page.captureScreenshot', {
      format: 'png',
      fromSurface: true,
      omitBackground: true,
    });

    writeFileSync(outPath, Buffer.from(data, 'base64'));
    console.log(
      `  rendered ${variant.file} (${metrics.width}x${metrics.height} @${DEVICE_SCALE_FACTOR}x, ${metrics.imgCount} images)`,
    );
  } finally {
    cdp.close();
    await fetch(`${debugOrigin}/json/close/${target.id}`).catch(() => {});
  }
}

async function main() {
  const { outDir, only } = parseArgs(process.argv.slice(2));
  const selected = only
    ? VARIANTS.filter((variant) => only.has(variant.id))
    : VARIANTS;
  if (selected.length === 0) {
    throw new Error(
      `No matching screenshot variants. Available: ${VARIANTS.map((v) => v.id).join(', ')}`,
    );
  }

  mkdirSync(outDir, { recursive: true });
  const browserPath = findBrowserExecutable();

  const vite = await createServer({
    root: desktopDir,
    configFile: path.join(desktopDir, 'vite.config.ts'),
    logLevel: 'silent',
    server: {
      host: '127.0.0.1',
      port: 0,
      strictPort: false,
      hmr: false,
    },
  });
  await vite.listen();

  const address = vite.httpServer?.address();
  if (!address || typeof address === 'string') {
    await vite.close();
    throw new Error('Failed to bind ephemeral Vite port.');
  }
  const baseUrl = `http://127.0.0.1:${address.port}`;

  const browser = await launchHeadlessBrowser(browserPath);
  try {
    console.log(
      `Rendering ${selected.length} launcher screenshots to ${outDir}...`,
    );
    for (const variant of selected) {
      await captureVariant(
        browser.debugOrigin,
        baseUrl,
        variant,
        path.join(outDir, variant.file),
      );
    }
  } finally {
    await browser.close();
    await vite.close();
  }
}

main().catch((error) => {
  console.error(error instanceof Error ? error.message : error);
  process.exit(1);
});
