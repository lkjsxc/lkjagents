#!/usr/bin/env node
'use strict';

const { execFile } = require('node:child_process');
const { EventEmitter } = require('node:events');
const { constants, mkdirSync, realpathSync } = require('node:fs');
const { open } = require('node:fs/promises');
const { createRequire } = require('node:module');
const { homedir } = require('node:os');
const path = require('node:path');
const { promisify } = require('node:util');

process.umask(0o077);

const extension = process.argv.includes('--extension');
const hostUpload = extension && process.argv.includes('--host-upload');
// Playwright uses this transfer ceiling when browser-side paths are unavailable.
const maxUploadBytes = 50 * 1024 * 1024;
const pool = process.argv.find(arg => arg.startsWith('--pool='))?.slice('--pool='.length)
  ?? (process.argv.includes('--ai-studio') ? 'studio' : 'general');
if (!['general', 'studio', 'pro', 'xhigh'].includes(pool))
  throw new Error('Invalid local browser window pool');
if (extension) {
  // The upstream relay's debug logs include transport metadata.
  delete process.env.DEBUG;
  delete process.env.PWDEBUG;
}
const state = process.env.CREW_STATE ?? path.join(homedir(), '.local/state/crew');
const assets = realpathSync.native(process.env.CREW_BROWSER_DIR || `${state || '.'}/browser`);
const base = process.env.CREW_BROWSER_TARGET ? realpathSync.native(process.env.CREW_BROWSER_TARGET) : assets;
const modules = path.join(assets, 'node/node_modules');
// Resolve from the installed assets, independently of the surrounding checkout.
const requireAsset = createRequire(path.join(modules, '..', 'package.json'));
const { createConnection } = requireAsset('@playwright/mcp');
const { chromium } = requireAsset('playwright');
const { StdioServerTransport } = requireAsset(path.join(modules, 'playwright-core/lib/utilsBundle.js'));
const tabCommand = path.join(__dirname, 'browser_tabs.py');
const run = promisify(execFile);
const front = process.argv.includes('--front');
const visual = process.argv.includes('--visual');
const idleSeconds = Number(process.env.CREW_BROWSER_IDLE_SECONDS ?? 120);
if (!Number.isFinite(idleSeconds) || idleSeconds < 1 || idleSeconds > 86400)
  throw new Error('CREW_BROWSER_IDLE_SECONDS must be between 1 and 86400');
const heavyResources = new Set(['image', 'media', 'font']);
const idleSafeTools = new Set([
  'browser_navigate', 'browser_navigate_back', 'browser_navigate_forward',
  'browser_tabs', 'browser_snapshot', 'browser_take_screenshot',
  'browser_console_messages', 'browser_network_requests',
]);
const outputDir = path.join(base, 'mcp-out');
mkdirSync(outputDir, { recursive: true, mode: 0o700 });

let opening;
let closing;
let stopping = false;

function preserveTab(session, webSlot) {
  if (!session) throw new Error('No local tab to preserve');
  if (session.preserve) {
    session.preservation = session.preserve(webSlot);
    return session.preservation.catch(error => {
      session.preservation = undefined;
      throw error;
    });
  }
  const args = [tabCommand, 'preserve', session.token];
  if (webSlot !== undefined) args.push('--web-slot', String(webSlot));
  session.preservation ??= run('/usr/bin/python3', args, { timeout: 12000 }).catch(error => {
    session.preservation = undefined;
    throw error;
  });
  return session.preservation;
}

async function release(session, preserve = Boolean(session?.preservation)) {
  if (!session) return;
  if (session.release)
    return preserve ? session.browser.close() : session.release();
  if (preserve) {
    try {
      await preserveTab(session);
    } finally {
      await session.browser?.close();
    }
    return;
  }
  try {
    // Closing this Playwright connection disconnects CDP and leaves the running Chrome intact.
    await session.browser?.close();
  } finally {
    await run('/usr/bin/python3', [tabCommand, 'release', session.token], { timeout: 12000 });
  }
}

async function leaseCDPTab() {
  const args = [tabCommand, 'allocate', String(process.pid)];
  if (front) args.push('--front');
  if (process.argv.includes('--ai-studio')) args.push('--ai-studio');
  const { stdout } = await run('/usr/bin/python3', args, { timeout: 12000 });
  const session = JSON.parse(stdout);
  try {
    session.browser = await chromium.connectOverCDP(session.endpoint, { noDefaults: true, timeout: 12000 });
    const context = session.browser.contexts()[0];
    const page = context.pages().find(candidate => candidate.url() === session.url);
    if (!page) throw new Error('owned crew tab is unavailable');
    if (process.argv.includes('--keep-active')) {
      // Keep this renderer active across navigation without selecting the tab or window.
      const cdp = await context.newCDPSession(page);
      await cdp.send('Emulation.setFocusEmulationEnabled', { enabled: true });
    }
    return { ...session, context, page };
  } catch (error) {
    await release(session);
    throw error;
  }
}

async function leaseContext() {
  const session = extension
    ? await require('./browser_extension.cjs').attach(base, outputDir, requireAsset, modules, pool, front)
    : await leaseCDPTab();
  const { context, page } = session;
  try {
    if (hostUpload)
      page.on('filechooser', chooser => {
        if (session.chooser) session.multipleChoosers = true;
        else session.chooser = chooser;
      });
    if (!visual && !extension) {
      await page.route('**/*', route =>
        heavyResources.has(route.request().resourceType()) ? route.abort() : route.fallback());
    }
    page.on('popup', popup => { void popup.close().catch(() => {}); });

    // Keep the Playwright context features that locators use, while exposing only the leased tab.
    const events = new EventEmitter();
    const scoped = {
      pages: () => page.isClosed() ? [] : [page],
      browser: () => null,
      newPage: async () => { throw new Error('Use the one tab assigned to this browser session'); },
      close: () => page.close(),
      route: (...args) => page.route(...args),
      unroute: (...args) => page.unroute(...args),
      on: events.on.bind(events),
      once: events.once.bind(events),
      off: events.off.bind(events),
      removeListener: events.removeListener.bind(events),
    };
    const scopedContext = new Proxy(context, {
      get(target, key) {
        if (Object.hasOwn(scoped, key)) return scoped[key];
        const value = Reflect.get(target, key, target);
        return typeof value === 'function' ? value.bind(target) : value;
      },
    });
    page.context = () => scopedContext;
    session.browser.once('disconnected', () => events.emit('close'));
    session.context = scopedContext;
    return session;
  } catch (error) {
    await release(session);
    throw error;
  }
}

function closeActive(preserve) {
  if (closing) return closing;
  const active = opening;
  opening = undefined;
  closing = (async () => {
    const session = await active?.catch(() => undefined);
    await release(session, preserve);
  })().finally(() => { closing = undefined; });
  return closing;
}

class CrewTransport extends StdioServerTransport {
  constructor() {
    super();
    this.requests = new Map();
    this.idleTimer = undefined;
    this.pinned = false;
    this.initializeId = undefined;
  }

  async start() {
    const dispatch = this.onmessage;
    this.onmessage = (message, ...args) => {
      const { method, params, id } = message;
      if (method === 'initialize')
        this.initializeId = id;
      if (method === 'tools/call' && params?.name === 'browser_run_code')
        params.name = 'browser_run_code_unsafe';
      if (method === 'tools/call' && params?.name === 'browser_tabs' && params.arguments?.action !== 'list') {
        if (id !== undefined)
          void this.send({ jsonrpc: '2.0', id, error: { code: -32602, message: 'Use the assigned browser tab' } });
        return;
      }
      if (method !== 'tools/call' || id === undefined)
        return dispatch(message, ...args);
      clearTimeout(this.idleTimer);
      const tool = params?.name;
      if (tool === 'browser_preserve') {
        this.pinned = true;
        return void this.preservationReply(id, async () => preserveTab(await opening, params.arguments?.web_slot));
      }
      if (tool === 'browser_close' && params.arguments?.preserve === true)
        return void this.preservationReply(id, () => closeActive(true));
      // A Playwright close call may lazily initialize a backend after a failed attach.
      if (tool === 'browser_close' && !opening && !closing)
        return void this.send({ jsonrpc: '2.0', id, result: { content: [] } });
      if (hostUpload && tool === 'crew_file_upload')
        return void this.checkedUpload(id, params.arguments ?? {});
      // An arbitrary action can start background work that outlives its RPC.
      // Hold that lease until explicit close or disconnect.
      const readOnlyCode = tool === 'browser_run_code_unsafe' && params.arguments?.readOnly === true;
      if (tool !== 'browser_close' && !idleSafeTools.has(tool) && !readOnlyCode)
        this.pinned = true;
      this.requests.set(id, tool);
      const pendingClose = closing;
      if (pendingClose)
        return void pendingClose.catch(() => {}).then(() => dispatch(message, ...args));
      return dispatch(message, ...args);
    };
    await super.start();
  }

  async checkedUpload(id, { url, file }) {
    const reply = (outcome, reason) => this.send({ jsonrpc: '2.0', id, result: { outcome, reason } });
    let attempted = false;
    try {
      const session = await opening;
      const chooser = session?.chooser;
      if (!chooser || session.uploadGranted)
        return reply('failed', 'no unused file chooser opened in the extension tab');
      if (typeof file !== 'string' || !path.isAbsolute(file))
        return reply('failed', 'FILE must be an absolute host path');
      const handle = await open(file, constants.O_RDONLY | constants.O_NONBLOCK);
      let payload;
      try {
        const info = await handle.stat();
        if (!info.isFile()) return reply('failed', 'FILE must be a readable regular file');
        if (info.size >= maxUploadBytes) return reply('failed', 'plain mode requires a file smaller than 50 MiB');
        const buffer = Buffer.alloc(info.size + 1);
        let read = 0;
        while (read < buffer.length) {
          const { bytesRead } = await handle.read(buffer, read, buffer.length - read, read);
          if (!bytesRead) break;
          read += bytesRead;
        }
        if (read !== info.size) return reply('failed', 'FILE changed size before selection');
        payload = { name: path.basename(file), buffer: buffer.subarray(0, read), lastModifiedMs: info.mtimeMs };
      } finally {
        await handle.close();
      }
      const frame = await chooser.element().ownerFrame();
      if (frame !== session.page.mainFrame() || session.multipleChoosers || session.uploadGranted)
        return reply('failed', 'the chooser did not identify one file input in the target page');
      if (session.page.url() !== url)
        return reply('failed', 'the target page navigated before file selection');
      session.uploadGranted = true;
      attempted = true;
      // The signed extension rejects browser-side paths via DOM.setFileInputFiles.
      await chooser.setFiles(payload, { timeout: 10000 });
      return reply('dispatched');
    } catch {
      return attempted ? reply('uncertain', 'the extension did not confirm file selection')
        : reply('failed', 'could not prepare the file for the extension chooser');
    }
  }

  async preservationReply(id, operation) {
    const message = { jsonrpc: '2.0', id };
    try {
      await operation();
      message.result = { content: [] };
    } catch {
      message.error = { code: -32000, message: 'Crew browser tab preservation needs a retry' };
    }
    await super.send(message);
  }

  async send(message) {
    if (message.id !== undefined && message.id === this.initializeId && message.result) {
      this.initializeId = undefined;
      message.result.instructions = 'Use browser_run_code_unsafe to return only the text or values you need. ' +
        'Set readOnly only for code that leaves no background work. Request browser_snapshot or browser_take_screenshot for accessibility or visual output. ' +
        'Reuse the assigned tab and close it when done.';
    }
    const tool = this.requests.get(message.id);
    if (Array.isArray(message.result?.tools)) {
      const runCode = message.result.tools.find(item => item.name === 'browser_run_code_unsafe');
      if (runCode?.inputSchema?.properties) {
        runCode.inputSchema.properties.readOnly = {
          type: 'boolean',
          description: 'Allow the tab to expire when idle. Set true only if this code cannot start work that continues after the call.',
        };
      }
    }
    if (tool === 'browser_close') {
      try {
        await closeActive(false);
        this.pinned = false;
      } catch {
        message = { jsonrpc: '2.0', id: message.id, error: { code: -32000, message: 'Crew browser tab cleanup needs a retry' } };
      }
    }
    if (tool && tool !== 'browser_take_screenshot' && Array.isArray(message.result?.content))
      message.result.content = message.result.content.filter(item => item.type === 'text');
    this.requests.delete(message.id);
    if (tool && !this.requests.size && !this.pinned && opening && !stopping) {
      this.idleTimer = setTimeout(() => {
        void closeActive().catch(() => console.error('Crew browser idle tab cleanup needs a retry'));
      }, idleSeconds * 1000);
      this.idleTimer.unref();
    }
    await super.send(message);
  }
}

async function main() {
  const server = await createConnection({
    browser: { isolated: false },
    outputDir,
    saveSession: false,
    codegen: 'none',
    snapshot: { mode: 'none' },
    imageResponses: 'allow', // The transport keeps image blocks only for explicit screenshots.
    ignoreRoots: true,
    webmcp: false,
  }, async () => {
    if (stopping) throw new Error('crew browser session is closing');
    if (closing) await closing;
    opening ??= leaseContext().catch(error => {
      opening = undefined;
      throw error;
    });
    return (await opening).context;
  });
  const transport = new CrewTransport();

  async function shutdown() {
    if (stopping) return;
    stopping = true;
    try {
      await closeActive();
      await server.close();
      process.exit(0);
    } catch {
      console.error('Crew browser tab cleanup needs a retry');
      process.exit(1);
    }
  }

  process.stdin.once('end', shutdown);
  process.once('SIGTERM', shutdown);
  process.once('SIGINT', shutdown);
  await server.connect(transport);
}

main().catch(error => {
  console.error(error.message);
  process.exit(1);
});
