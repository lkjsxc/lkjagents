'use strict';

const { execFile } = require('node:child_process');
const fs = require('node:fs/promises');
const { constants } = require('node:fs');
const path = require('node:path');
const { setTimeout: delay } = require('node:timers/promises');
const { promisify } = require('node:util');

const launcher = path.join(__dirname, 'browser_extension.py');
const run = promisify(execFile);

async function pairingToken(base) {
  let file;
  try {
    file = await fs.open(path.join(base, 'extension-token'), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    const stat = await file.stat();
    if (!stat.isFile() || stat.uid !== process.getuid() || (stat.mode & 0o077) || stat.size > 256)
      throw new Error('invalid pairing file');
    const token = (await file.readFile('utf8')).trim();
    if (!/^[A-Za-z0-9_-]+$/.test(token))
      throw new Error('invalid token');
    return token;
  } catch {
    throw new Error('Provision the Playwright pairing token privately in the crew browser extension-token file (mode 0600)');
  } finally {
    await file?.close();
  }
}

async function exists(file) {
  return fs.access(file).then(() => true, () => false);
}

async function until(condition, milliseconds) {
  const end = Date.now() + milliseconds;
  do {
    if (await condition()) return true;
    await delay(100);
  } while (Date.now() < end);
  return false;
}

async function attach(base, outputDir, requireAsset, modules, pool, front) {
  const { tools } = requireAsset(path.join(modules, 'playwright-core/lib/coreBundle.js'));
  const endpoint = await fs.stat(path.join(base, 'extension-launch.sock')).catch(() => undefined);
  if (!endpoint?.isSocket())
    throw new Error('The plain Chrome window launcher is unavailable in the browser service');
  const token = await pairingToken(base);
  const directory = await fs.mkdtemp(path.join(base, 'extension-lease-'));
  let browser;
  let release;
  let preservation;

  function preserve(webSlot) {
    const args = ['preserve', path.basename(directory)];
    if (webSlot !== undefined) args.push(String(webSlot));
    preservation ??= run(launcher, args, { timeout: 12000 }).catch(error => {
      preservation = undefined;
      throw error;
    });
    return preservation;
  }

  function close() {
    release ??= (async () => {
      // The supervisor can close this exact app window even if debugger attach failed.
      await fs.writeFile(path.join(directory, 'close'), '');
      try {
        if (await until(() => exists(path.join(directory, 'closed')), 9000)) {
          if (await exists(path.join(directory, 'failed')))
            throw new Error('Extension window cleanup could not be verified');
          return;
        }
        throw new Error('Extension window cleanup did not finish');
      } finally {
        await browser?.close().catch(() => {});
        if (await exists(path.join(directory, 'closed')) && (
          !await exists(path.join(directory, 'failed')) || !await exists(path.join(directory, 'window.json'))
        ))
          await fs.rm(directory, { recursive: true, force: true });
      }
    })();
    return release;
  }

  try {
    const options = {
      extension: true,
      executablePath: launcher,
      userDataDir: path.join(base, 'profile'),
      browser: 'chrome-beta',
      profileDirName: 'Default',
      tabGroup: false,
      background: !front,
      outputDir,
    };
    const config = await tools.resolveCLIConfigForMCP(options, {});
    Object.assign(process.env, {
      CREW_EXTENSION_LEASE: directory,
      CREW_EXTENSION_BROKER_PID: String(process.pid),
      CREW_EXTENSION_POOL: pool,
      CREW_EXTENSION_FRONT: front ? '1' : '0',
      PLAYWRIGHT_MCP_EXTENSION_TOKEN: token,
    });
    try {
      ({ browser } = await tools.createBrowserWithInfo(
        config, { clientName: 'Crew local browser' }, options,
        { title: 'Crew local browser', workspaceDir: process.cwd() }
      ));
    } finally {
      delete process.env.PLAYWRIGHT_MCP_EXTENSION_TOKEN;
      delete process.env.CREW_EXTENSION_LEASE;
      delete process.env.CREW_EXTENSION_BROKER_PID;
      delete process.env.CREW_EXTENSION_POOL;
      delete process.env.CREW_EXTENSION_FRONT;
    }
    const context = browser.contexts()[0];
    const pages = context?.pages();
    if (pages?.length !== 1 || pages[0].url() !== 'about:blank'
        || !await until(() => exists(path.join(directory, 'opened')), 7000))
      throw new Error('The extension did not attach one new crew tab');
    browser.once('disconnected', () => {
      if (!preservation)
        void close().catch(() => console.error('Extension window cleanup was not confirmed'));
    });
    return { browser, context, page: pages[0], release: close, preserve };
  } catch {
    const refusal = await fs.readFile(path.join(directory, 'refusal'), 'utf8').catch(() => '');
    await close().catch(() => {});
    throw new Error(refusal || 'Playwright extension did not attach a new tab. Check the installed version and pairing in plain Chrome.');
  }
}

module.exports = { attach };
