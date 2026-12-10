// Smoke test: drives the built annotate binary over MCP (stdio) with a real
// browser. cargo test never launches one, so the browser lookup, the launch
// and the MCP wiring are only checked here.
//
//   node tests/smoke.mjs [binary]        default: target/debug/annotate
//
// Needs Node 22 or later, and on Linux a display (xvfb-run -a node ...). Set
// ANNOTATE_BROWSER to try a browser annotate doesn't look for. Annotations
// and browser profiles go to a temp folder that is removed at the end.
import { spawn } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const windows = process.platform === 'win32';
const binary = resolve(process.argv[2] ?? join('target', 'debug', windows ? 'annotate.exe' : 'annotate'));
const temp = mkdtempSync(join(tmpdir(), 'annotate-smoke-'));
const servers = [];
/** Profiles a browser of this run may still have open. */
const profiles = [];

function check(passed, what, detail = '') {
  if (!passed) throw new Error(detail ? what + ': ' + detail : what);
  console.log('ok    ' + what);
}

/** An annotate server with its own annotation folder and browser profile. */
async function start(name, env = {}) {
  const dir = join(temp, name);
  const store = join(dir, 'annotations');
  const profile = join(dir, 'profile');
  mkdirSync(dir, { recursive: true });
  profiles.push(profile);
  const child = spawn(binary, [], {
    cwd: dir,
    env: { ...process.env, ANNOTATE_DIR: store, ANNOTATE_PROFILE: profile, ...env },
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  servers.push(child);
  const exited = new Promise((done) => child.on('exit', done));
  const answers = new Map();
  let buffer = '';
  child.stdout.setEncoding('utf8').on('data', (chunk) => {
    buffer += chunk;
    for (let end; (end = buffer.indexOf('\n')) >= 0; buffer = buffer.slice(end + 1)) {
      const line = buffer.slice(0, end).trim();
      if (!line) continue;
      const message = JSON.parse(line);
      answers.get(message.id)?.(message);
      answers.delete(message.id);
    }
  });
  const send = (message) => child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...message }) + '\n');
  let ids = 0;
  const request = (method, params) =>
    new Promise((done, fail) => {
      const id = ++ids;
      const timer = setTimeout(() => fail(new Error(method + ': no answer in 90 s')), 90_000);
      answers.set(id, (message) => {
        clearTimeout(timer);
        done(message);
      });
      send({ id, method, params });
    });
  /** A tool call: its text, how many images, its size, or the error it gave. */
  const call = async (tool, args = {}) => {
    const { result, error } = await request('tools/call', { name: tool, arguments: args });
    const content = result?.content ?? [];
    const text = content.filter((c) => c.type === 'text').map((c) => c.text).join('\n');
    return {
      text,
      images: content.filter((c) => c.type === 'image' && c.data).length,
      size: JSON.stringify(content).length,
      error: error?.message ?? (result?.isError ? text : undefined),
    };
  };
  const hello = await request('initialize', {
    protocolVersion: '2025-11-25',
    capabilities: {},
    clientInfo: { name: 'annotate-smoke', version: '0' },
  });
  check(hello.result?.serverInfo?.name === 'annotate', name + ': the server answers initialize', JSON.stringify(hello));
  send({ method: 'notifications/initialized' });
  return { store, profile, call, child, exited };
}

/** Where the browser on this profile listens: Chromium writes it there, Dia one folder down. */
async function devtools(profile, wait = 0) {
  for (const until = Date.now() + wait; ; await sleep(100)) {
    for (const dir of [profile, join(profile, 'User Data')]) {
      try {
        const [port, path] = readFileSync(join(dir, 'DevToolsActivePort'), 'utf8').split('\n');
        if (Number(port) && path) return { port: Number(port), path: path.trim() };
      } catch {}
    }
    if (Date.now() >= until) return null;
  }
}

/** True once nothing listens on the port: the browser that had it is gone. */
async function gone(port, wait) {
  for (const until = Date.now() + wait; Date.now() < until; await sleep(200)) {
    const socket = net.connect({ host: '127.0.0.1', port });
    const open = await new Promise((done) => socket.once('connect', () => done(true)).once('error', () => done(false)));
    socket.destroy();
    if (!open) return true;
  }
  return false;
}

/** Closes a browser this run left open, so a failed run leaves no window. */
async function closeLeftover(profile) {
  const at = await devtools(profile);
  if (!at || (await gone(at.port, 300))) return;
  const socket = new WebSocket('ws://127.0.0.1:' + at.port + at.path);
  socket.onopen = () => socket.send(JSON.stringify({ id: 1, method: 'Browser.close' }));
  await gone(at.port, 5_000);
}

async function main() {
  const server = await start('main');

  const refused = await server.call('status');
  check(refused.error?.includes('guide-gate'), 'tools refuse before the guide was read', JSON.stringify(refused));
  const guide = await server.call('guide');
  check(guide.text.includes('name: feedback-loop-skill'), 'guide returns the skill text');
  const status = JSON.parse((await server.call('status')).text);
  check(status.window_open === false && status.browser, 'status answers after the guide', JSON.stringify(status));
  console.log('      annotate ' + status.version + ', browser ' + status.browser);

  const opened = await server.call('open_page', { url: 'about:blank' });
  check(opened.text.startsWith('Opened'), 'open_page launches the browser', opened.error ?? opened.text);
  const browser = await devtools(server.profile);
  check(browser, "the browser runs on annotate's profile");
  const shot = await server.call('screenshot');
  check(shot.images === 1, 'screenshot returns an image', shot.error ?? shot.text);

  // A pin, as the overlay stores one.
  mkdirSync(server.store, { recursive: true });
  const file = join(server.store, 'a-1.json');
  writeFileSync(join(server.store, 'a-1.webp'), 'webp');
  writeFileSync(
    file,
    JSON.stringify({
      id: 'a-1', created: 1, status: 'open', url: 'https://x.test/', title: 't',
      prompt: 'Make the title blue', mode: 'element',
      rect: { x: 0, y: 0, width: 1, height: 1 }, scroll_x: 0, scroll_y: 0,
      viewport_width: 1, viewport_height: 1, device_pixel_ratio: 1,
      selector: 'h1.hero', html: '<h1 class="hero">Welkom</h1>', text: 'Welkom',
      image: 'a-1.webp', resolution: null,
    }),
  );
  const whole = await server.call('wait_for_annotation', { timeout_secs: 20 });
  check(
    whole.text.includes('Make the title blue') && whole.text.includes('Welkom') && whole.images === 1,
    'wait_for_annotation returns the whole pin',
    whole.error ?? whole.text,
  );

  // The user replies in the panel: the pin is open again.
  const pin = JSON.parse(readFileSync(file, 'utf8'));
  pin.messages.push({ from: 'user', text: 'Navy, not royal blue', at: 1 });
  pin.status = 'open';
  writeFileSync(file, JSON.stringify(pin));
  const reply = await server.call('wait_for_annotation', { timeout_secs: 20 });
  check(
    reply.text.includes('Navy, not royal blue') && !reply.text.includes('Welkom') && reply.images === 0 && reply.size < whole.size,
    'a reply comes back short, without the image',
    reply.error ?? reply.text,
  );

  // The host ends the session: the server exits and closes its window.
  server.child.stdin.end();
  const code = await Promise.race([server.exited, sleep(20_000, 'still running')]);
  check(code === 0, 'the server exits when its input closes', String(code));
  check(await gone(browser.port, 10_000), 'and closes its browser window');

  // The trial of a named browser ends here: whether it can be driven is known.
  if (process.env.ANNOTATE_BROWSER) return;

  // A browser named with ANNOTATE_BROWSER that starts on another profile. The
  // launcher drops annotate's flags, the way a browser that ignores
  // --user-data-dir would, and it doesn't exec: annotate's child is the
  // launcher, and the browser is the launcher's child.
  const other = join(temp, 'other profile');
  profiles.push(other);
  const launcher = join(temp, windows ? 'launcher.cmd' : 'launcher.sh');
  const flags = ' --remote-debugging-port=0 --no-first-run --no-default-browser-check --use-mock-keychain --password-store=basic --user-data-dir="' + other + '"';
  writeFileSync(
    launcher,
    windows ? '@"' + status.browser + '"' + flags + '\r\n' : '#!/bin/sh\n"' + status.browser + '"' + flags + '\n',
  );
  chmodSync(launcher, 0o755);
  const named = await start('named', { ANNOTATE_BROWSER: launcher });
  await named.call('guide');
  const opening = named.call('open_page', { url: 'about:blank' });
  const stray = await devtools(other, 60_000);
  const result = await opening;
  check(stray, 'the launcher starts the browser on another profile', result.error ?? result.text);
  check(
    result.error?.includes("annotate's own profile") && result.error.includes('closed it again'),
    'a named browser on another profile is refused',
    result.error ?? result.text,
  );
  check(await gone(stray.port, 10_000), 'and the browser its launcher started is closed');
}

let failed = false;
try {
  await main();
  console.log('smoke test passed');
} catch (e) {
  failed = true;
  console.error('FAIL  ' + e.message);
} finally {
  for (const child of servers) child.kill();
  for (const profile of profiles) await closeLeftover(profile).catch(() => {});
  try {
    rmSync(temp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  } catch {}
}
process.exit(failed ? 1 : 0);
