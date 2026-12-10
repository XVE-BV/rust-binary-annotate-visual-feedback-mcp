// Smoke test: drives the built annotate binary over MCP (stdio) with a real
// browser, and the overlay in that browser the way a user does, with keys and
// clicks over DevTools. cargo test never launches a browser, so the browser
// lookup, the launch, the MCP wiring and the overlay are only checked here.
//
//   node tests/smoke.mjs [binary]        default: target/debug/annotate
//
// Needs Node 22 or later, and on Linux a display (xvfb-run -a node ...). Set
// ANNOTATE_BROWSER to try a browser annotate doesn't look for. Annotations
// and browser profiles go to a temp folder that is removed at the end.
import { spawn } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const windows = process.platform === 'win32';
const binary = resolve(process.argv[2] ?? join('target', 'debug', windows ? 'annotate.exe' : 'annotate'));
const temp = mkdtempSync(join(tmpdir(), 'annotate-smoke-'));
const servers = [];
const sites = [];
/** Profiles a browser of this run may still have open. */
const profiles = [];
/** Modifier keys, as DevTools numbers them. */
const ALT = 1;
const CTRL = 2;

function check(passed, what, detail = '') {
  if (!passed) throw new Error(detail ? what + ': ' + detail : what);
  console.log('ok    ' + what);
}

/** An annotate server with its own project, annotation folder and browser profile. */
async function start(name, env = {}) {
  const dir = join(temp, name);
  const store = join(dir, 'annotations');
  const profile = join(dir, 'profile');
  // The project is a folder of its own: annotate watches it for code changes
  // to reload the page, and pins and browser files are not code.
  const project = join(dir, 'project');
  mkdirSync(project, { recursive: true });
  profiles.push(profile);
  const child = spawn(binary, [], {
    cwd: project,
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

/** Waits until probe() gives something, at most `wait` ms. */
async function until(probe, wait = 10_000) {
  for (const end = Date.now() + wait; ; await sleep(100)) {
    const value = await probe();
    if (value || Date.now() >= end) return value;
  }
}

/** The tabs of the browser that listens on this port. */
const tabs = async (port) =>
  (await (await fetch('http://127.0.0.1:' + port + '/json/list')).json()).filter((target) => target.type === 'page');

// A page for the overlay to sit on. Its own script records what it gets to
// see of the keyboard, and how often the overlay takes the focus. One class
// name holds half a surrogate pair: a selector made of it is JSON that the
// server can't read.
const PAGE = `<!doctype html><title>Smoke</title>
<h1>Title</h1>
<ul><li id="x">first</li><li id="x">second</li></ul>
<form><p>in a form</p><input name="children"></form>
<p data-odd>odd</p>
<script>
  window.seen = [];
  window.prompts = 0;
  for (const type of ['keydown', 'keyup', 'keypress', 'beforeinput', 'input', 'paste']) {
    addEventListener(type, () => seen.push(type), true);
  }
  addEventListener('focusin', (e) => { if (e.target.hasAttribute?.('popover')) prompts++; }, true);
  document.querySelector('[data-odd]').className = 'half\\ud83d';
</script>`;

async function serve(html) {
  const site = http.createServer((request, response) => response.setHeader('content-type', 'text/html; charset=utf-8').end(html));
  sites.push(site);
  await new Promise((done) => site.listen(0, '127.0.0.1', done));
  return 'http://127.0.0.1:' + site.address().port + '/';
}

/** A user at a tab: keys, clicks and typed text go in over DevTools, as real input does. */
async function user(tab) {
  const socket = new WebSocket(tab.webSocketDebuggerUrl);
  await new Promise((done, fail) => {
    socket.onopen = done;
    socket.onerror = () => fail(new Error('no DevTools connection to the tab'));
  });
  const answers = new Map();
  socket.onmessage = (event) => {
    const message = JSON.parse(event.data);
    answers.get(message.id)?.(message);
    answers.delete(message.id);
  };
  let ids = 0;
  const cdp = (method, params = {}) =>
    new Promise((done) => {
      answers.set(++ids, done);
      socket.send(JSON.stringify({ id: ids, method, params }));
    });
  /** In the page's own world, where the page's scripts run and the overlay's don't. */
  const page = async (expression) => (await cdp('Runtime.evaluate', { expression, returnByValue: true })).result?.result?.value;
  // Keys go to the page that has the focus, also when another window of the
  // system is in front, as on a CI runner.
  await cdp('Emulation.setFocusEmulationEnabled', { enabled: true });
  await cdp('Page.bringToFront');
  return {
    page,
    /** One key, down and up. With `text` it types that character. */
    key: async (key, code, keyCode, modifiers = 0, text) => {
      const event = { key, code, windowsVirtualKeyCode: keyCode, modifiers };
      await cdp('Input.dispatchKeyEvent', text ? { type: 'keyDown', text, ...event } : { type: 'rawKeyDown', ...event });
      await cdp('Input.dispatchKeyEvent', { type: 'keyUp', ...event });
    },
    type: (text) => cdp('Input.insertText', { text }),
    /** A click on the element the expression gives, near its left edge. */
    click: async (element) => {
      const [x, y] = await page(`(() => { const b = ${element}.getBoundingClientRect(); return [b.left + Math.min(b.width / 2, 20), b.top + b.height / 2]; })()`);
      await cdp('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y });
      await cdp('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', buttons: 1, clickCount: 1 });
      await cdp('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1 });
    },
    close: () => socket.close(),
  };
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

  // The overlay, with a user at it, on a page whose own script watches the keyboard.
  const site = await serve(PAGE);
  const onSite = await server.call('open_page', { url: site });
  check(onSite.text.startsWith('Opened'), 'open_page goes to a page', onSite.error ?? onSite.text);
  const [tab, ...more] = await tabs(browser.port);
  check(tab?.url === site && more.length === 0, 'in the one tab the window has', [tab, ...more].map((t) => t?.url).join(', '));
  const at = await user(tab);
  const shown = () => at.page("getComputedStyle(document.querySelector('[popover=manual]')).display !== 'none'");
  const inPrompt = () => at.page("document.activeElement?.getAttribute('popover') === 'manual'");
  const stored = (id) => JSON.parse(readFileSync(join(server.store, id + '.json'), 'utf8'));
  const pins = () => readdirSync(server.store).filter((name) => name.endsWith('.json')).length;
  /** Picks an element and types a prompt for it: the words, then a full stop as a key. */
  const prompt = async (element, words) => {
    if (!(await until(shown))) throw new Error('the overlay is not on the page');
    await at.click(element);
    if (!(await until(inPrompt))) throw new Error('no prompt after a click on ' + element);
    await at.page('seen.length = 0');
    await at.type(words);
    await at.key('.', 'Period', 190, 0, '.');
  };
  const send = () => at.key('Enter', 'Enter', 13, CTRL);
  const pickUp = () => server.call('wait_for_annotation', { timeout_secs: 20 });

  check(await until(shown), 'the overlay is on the page');
  // A user has clicked the page before they type in it.
  await at.click("document.querySelector('h1')");
  await at.key('a', 'KeyA', 65, ALT);
  check(await until(() => at.page("sessionStorage.getItem('annotate-active') === '1'")), 'Alt+A starts annotating');

  await prompt("document.querySelectorAll('li')[1]", 'Second item');
  const saw = await at.page('seen.join()');
  check(saw === '', "the page's own scripts see nothing of a prompt being typed", saw);
  await send();
  const second = await pickUp();
  check(second.text.includes('Second item.') && second.images === 1, 'a prompt sent from the overlay arrives as a pin with its screenshot', second.error ?? second.text);
  const id = /"id": "(a-\d+)"/.exec(second.text)?.[1];
  const { selector } = stored(id);
  const found = await at.page(`(() => { const all = document.querySelectorAll(${JSON.stringify(selector)}); return all.length + ' ' + all[0]?.textContent; })()`);
  check(found === '1 second', 'its selector finds that element alone, though another one has the same id', selector + ': ' + found);
  const done = await server.call('resolve_annotation', { id, note: 'Done.' });
  check(done.text.includes('marked done') && stored(id).status === 'done', 'resolve_annotation marks it done', done.error ?? done.text);

  await prompt("document.querySelector('form p')", 'In the form');
  // Option+A on a Mac: the key A with Alt held, and it types a letter.
  await at.key('å', 'KeyA', 65, ALT, 'å');
  check(await at.page("sessionStorage.getItem('annotate-active') === '1'"), 'Option+A in a prompt is a letter, not the shortcut');
  await send();
  const inForm = await pickUp();
  check(inForm.text.includes('In the form.'), 'an element of a form with a control named "children" can be annotated', inForm.error ?? inForm.text);

  // The selector of this one is JSON the server can't read. The prompt has to
  // come back with what was typed, and go out once the page is in order.
  await prompt("document.querySelector('[data-odd]')", 'Kept');
  const [pinsBefore, promptsBefore] = [pins(), await at.page('prompts')];
  await send();
  const back = await until(async () => (await at.page('prompts')) > promptsBefore && (await inPrompt()));
  check(back && pins() === pinsBefore, 'a prompt the server cannot read comes back, and no pin is made of it');
  await at.page("document.querySelector('[data-odd]').className = 'even'");
  await send();
  const kept = await pickUp();
  check(kept.text.includes('Kept.'), 'with its text: it is sent once the page is in order', kept.error ?? kept.text);

  const item = await server.call('inspect', { selector: 'li' });
  check(!item.error && JSON.parse(item.text).matches === 2, 'inspect describes an element of the page', item.error ?? item.text);
  at.close();

  // Another Claude Code session on the same profile: the window is taken.
  const rival = await start('second', { ANNOTATE_PROFILE: server.profile });
  await rival.call('guide');
  const taken = await rival.call('open_page', { url: 'about:blank' });
  check(taken.error?.includes('another Claude Code session'), 'a second session does not take the window', taken.error ?? taken.text);
  rival.child.stdin.end();
  await Promise.race([rival.exited, sleep(20_000)]);
  check((await server.call('screenshot')).images === 1, 'and the first session still has it when the second one ends');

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
  for (const site of sites) site.close();
  for (const profile of profiles) await closeLeftover(profile).catch(() => {});
  try {
    rmSync(temp, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
  } catch {}
}
process.exit(failed ? 1 : 0);
