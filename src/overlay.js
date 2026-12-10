// Annotate overlay. Injected by the annotate MCP server into every page of its
// browser window, in an isolated script world: the page's own scripts can't
// reach its code or its state. Drag = select an area, click = select an
// element, then type a prompt.
// Ctrl+click cycles through stacked elements; Alt+arrows adjust the pick.
// Pins open a side panel with the screenshot, the request and the conversation.
//
// Talking to the server: window.__annotate(json) sends, a binding that exists
// only in this isolated world; the server answers by calling
// __annotateReceive(name, value), in this world too. The page's scripts can
// call neither, so they can't forge pins or listen in.
//
// What the user sees is in the page's document all the same, in two closed
// shadow roots. The page can tell that the overlay is there and that the
// pointer is on it, and it can cover or remove it. It can't look inside, and
// what is typed into a prompt or a reply is stopped before any listener of
// the page runs (see the listeners below).
(() => {
	// Top frame only: a same-origin iframe (the Site Editor canvas, a preview)
	// would get its own dock, and its annotations would carry the frame's URL
	// and frame-relative coordinates.
	if (window !== window.top || window.__annotateLoaded) return;
	window.__annotateLoaded = true;
	// Server state by name (pins, live, image, …). It can arrive before boot().
	const state = {};
	// Readable for checks over DevTools in this world; the page can't reach it.
	Object.defineProperty(globalThis, '__annotateState', { get: () => ({ ...state }) });
	let receive = null;
	globalThis.__annotateReceive = (name, value) => {
		if (value === null) delete state[name];
		else state[name] = value;
		receive?.(name, value);
	};

	const ACCENT = '#2271b1';
	const STATUS = {
		open: { color: ACCENT, label: 'Open' },
		doing: { color: '#dba617', label: 'Claude is on it' },
		waiting: { color: '#7e57c2', label: 'Claude asks you' },
		done: { color: '#00a32a', label: 'Done: check it' },
		approved: { color: '#646970', label: 'Approved' },
	};
	// How a linked pin reads in the panel (see link_annotations).
	const LINKS = {
		conflicts: '⚠ Conflicts with', duplicates: '⧉ Duplicate of', depends_on: '⏳ Waits for',
		blocks: '⛓ Needed by', related: '↔ Related to',
	};
	const STYLE_PROPS = ['display', 'position', 'width', 'height', 'margin', 'padding', 'font-family', 'font-size',
		'font-weight', 'line-height', 'color', 'background-color', 'border', 'border-radius', 'gap', 'text-align'];
	const send = (msg) => window.__annotate(JSON.stringify(msg));

	// Properties of the page's elements are read with the prototype's own getters
	// and methods. On a <form>, a control named "children", "attributes" or
	// "parentElement" hides the property of that name, and <img name="title">
	// does the same to document.title.
	const getter = (proto, name) => {
		const { get } = Object.getOwnPropertyDescriptor(proto, name);
		return (node) => get.call(node);
	};
	const method = (proto, name) => (node, ...args) => proto[name].call(node, ...args);
	const innerText = getter(HTMLElement.prototype, 'innerText');
	const dom = {
		parent: getter(Node.prototype, 'parentElement'),
		children: getter(Element.prototype, 'children'),
		first: getter(Element.prototype, 'firstElementChild'),
		before: getter(Element.prototype, 'previousElementSibling'),
		after: getter(Element.prototype, 'nextElementSibling'),
		attributes: getter(Element.prototype, 'attributes'),
		classes: getter(Element.prototype, 'classList'),
		name: getter(Element.prototype, 'localName'),
		html: getter(Element.prototype, 'outerHTML'),
		text: (el) => (el instanceof HTMLElement ? innerText(el) || '' : ''),
		attr: method(Element.prototype, 'getAttribute'),
		box: method(Element.prototype, 'getBoundingClientRect'),
		contains: method(Node.prototype, 'contains'),
		title: getter(Document.prototype, 'title'),
	};

	// Source hints the site adds as data-annotate-* attributes (nearest first),
	// plus page-level context from <script type="application/json" id="annotate-context">.
	function sourceFor(el) {
		const chain = [];
		for (let e = el; e && e !== document.documentElement && chain.length < 40; e = dom.parent(e)) {
			const hint = {};
			for (const a of dom.attributes(e)) if (a.name.startsWith('data-annotate-')) hint[a.name.slice(14)] = a.value.slice(0, 500).toWellFormed();
			if (Object.keys(hint).length) chain.push(hint);
		}
		return { chain, page: pageContext() };
	}

	// What the page says about itself goes into every pin, so it has to be small
	// enough to store, shallow enough for the server's JSON reader (128 levels)
	// and free of half surrogate pairs, which that reader refuses.
	function pageContext() {
		const raw = document.getElementById('annotate-context')?.textContent || '';
		if (!raw || raw.length > 20000) return null;
		let page;
		try { page = JSON.parse(raw); } catch { return null; }
		const deep = (v, n) => n > 32 || (v !== null && typeof v === 'object' && Object.values(v).some((x) => deep(x, n + 1)));
		if (deep(page, 0)) return null;
		const whole = (v) => {
			if (typeof v === 'string') return v.toWellFormed();
			if (Array.isArray(v)) return v.map(whole);
			if (v !== null && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k.toWellFormed(), whole(x)]));
			return v;
		};
		return whole(page);
	}

	function stylesFor(el) {
		const cs = getComputedStyle(el);
		return Object.fromEntries(STYLE_PROPS.map((p) => [p, cs.getPropertyValue(p)]));
	}

	// The inspect and screenshot tools ask here about one element; null when the
	// selector matches nothing. Asked in this world, where the page's scripts
	// can't swap the functions it uses (a patched querySelector or JSON), and
	// the answer has a fixed shape and size.
	globalThis.__annotateInspect = (selector) => {
		const el = document.querySelector(selector);
		if (!el) return null;
		const b = dom.box(el);
		return {
			matches: document.querySelectorAll(selector).length,
			// In document coordinates, as a screenshot's clip takes them.
			rect: { x: b.left + scrollX, y: b.top + scrollY, width: b.width, height: b.height },
			html: dom.html(el).slice(0, 3000).toWellFormed(),
			text: dom.text(el).trim().slice(0, 500).toWellFormed(),
			styles: stylesFor(el),
			source: sourceFor(el),
		};
	};

	// What the user types into the overlay is the overlay's alone. These are the
	// window's first listeners (this script runs before any of the page's), in
	// the capture phase, so they get each key and each change of a text before
	// anything else does. When it is the overlay's, nothing comes after them:
	// no shortcut of the page, and no script that logs keys. The overlay's own
	// handling of keys is in boot(), in keys.
	let host = null;
	let keys = null;
	for (const type of ['keydown', 'keyup', 'keypress', 'beforeinput', 'input', 'compositionstart', 'compositionupdate', 'compositionend', 'paste', 'copy', 'cut']) {
		addEventListener(type, (e) => {
			// Made by a script, not by the user: not ours to act on.
			if (!e.isTrusted) return;
			const mine = host !== null && e.target === host;
			if (mine) e.stopImmediatePropagation();
			keys?.(e, mine);
		}, true);
	}

	function boot() {
		// Read here, not at load: this script runs before the document exists.
		const html = document.documentElement;
		const ui = document.createElement('div');
		host = ui;
		ui.style.cssText = 'all:initial;position:fixed;inset:0;z-index:2147483647;pointer-events:none;';
		const pinsHost = document.createElement('div');
		pinsHost.style.cssText = 'all:initial;position:absolute;left:0;top:0;width:0;height:0;z-index:2147483646;pointer-events:none;';
		html.append(pinsHost, ui);
		// The top layer: above every stacking context the page makes, and fixed to
		// the viewport even when the page puts a transform on <html> or <body>.
		// The inline `all:initial` above undoes the browser's [popover] styles.
		try { ui.popover = 'manual'; ui.showPopover(); } catch { /* no popover support: z-index only */ }

		const root = ui.attachShadow({ mode: 'closed' });
		const pins = pinsHost.attachShadow({ mode: 'closed' });
		const statusCss = Object.entries(STATUS).map(([k, s]) =>
			`.pin.${k}, .chip.${k} { background: ${s.color}; } .outline.${k} { border-color: ${s.color}; }`).join('\n');
		root.innerHTML = `<style>
			* { box-sizing: border-box; font: 14px/1.45 -apple-system, "Segoe UI", Roboto, sans-serif; }
			.layer { position: fixed; inset: 0; cursor: crosshair; display: none; pointer-events: auto; z-index: 1; }
			.box, .hover { position: fixed; display: none; z-index: 1; border: 2px dashed ${ACCENT}; background: rgba(34,113,177,.08); }
			.hover { border-style: solid; border-width: 1px; }
			.badge { position: fixed; display: none; z-index: 4; background: #1d2327; color: #fff; font-size: 12px; padding: 2px 7px; border-radius: 3px; }

			/* Dock: a dark pill sunk half below the bottom edge, rising on hover, focus,
			   while annotating or with the trash armed (the kimai tracker's mobile menu).
			   Above the drawing layer, or the layer would swallow its clicks. */
			.dock { position: fixed; z-index: 2; right: 18px; bottom: 0; display: flex; pointer-events: auto;
				border: 1px solid rgba(255,255,255,.12); border-radius: 999px; background: #272727; color: #fff;
				box-shadow: 0 8px 24px rgba(0,0,0,.5); transform: translateY(64%);
				transition: transform .15s ease, box-shadow .15s ease; }
			.dock:hover, .dock:has(:focus-visible), .dock.up { transform: translateY(-10px); box-shadow: 0 14px 32px rgba(0,0,0,.5); }
			/* Invisible strip under the pill's lower half and below it, moving with it:
			   once raised it fills the gap to the window edge and the notches beside the
			   round bottom corners, so the pointer there keeps it up instead of the pill
			   rising, losing the hover, sinking and rising again. Behind the buttons, and
			   inert while .up holds the pill, so the gap still reaches the drawing layer. */
			.dock::after { content: ''; position: absolute; z-index: -1; left: -1px; right: -1px; top: 50%; bottom: -16px; }
			.dock.up::after { pointer-events: none; }
			.dock button { border: 0; background: transparent; color: inherit; cursor: pointer; height: 38px; font: 500 14px/1 system-ui, sans-serif;
				border-left: 1px solid rgba(255,255,255,.12); display: grid; place-items: center; }
			.dock button:hover:not(:disabled) { background: rgba(255,255,255,.06); }
			.dock button:first-child { border-left: 0; border-radius: 999px 0 0 999px; padding: 0 16px; }
			.dock button:last-of-type { border-radius: 0 999px 999px 0; }
			.dock .fab.on, .dock .trash.armed { color: #ff6b6b; }
			.dock .icon { width: 42px; }
			.dock .icon svg { width: 17px; height: 17px; fill: currentColor; }
			.dock .live.off { color: rgba(255,255,255,.5); }
			.dock .trash:disabled, .dock .chat:disabled { cursor: default; color: rgba(255,255,255,.5); }
			.dock .chat { position: relative; }
			/* On the pill's top edge, so the count shows even while the dock is sunk. */
			.dock .count { position: absolute; top: -8px; right: 1px; display: none; min-width: 18px; height: 18px; padding: 0 5px;
				border-radius: 999px; background: #d63638; color: #fff; font: 700 11px/18px system-ui, sans-serif; text-align: center;
				box-shadow: 0 0 0 2px #272727; }
			.dock .count.show { display: block; }
			.tip { position: absolute; right: 0; bottom: calc(100% + 10px); display: none; white-space: nowrap; background: #272727;
				border: 1px solid rgba(255,255,255,.12); color: #fff; font-size: 12px; padding: 5px 9px; border-radius: 6px;
				box-shadow: 0 8px 24px rgba(0,0,0,.5); }
			.tip::after { content: ''; position: absolute; right: 15px; top: 100%; border: 6px solid transparent; border-top-color: #272727; }
			.tip.show { display: block; }
			.toast { position: fixed; right: 18px; bottom: 66px; z-index: 2; display: none; max-width: calc(100% - 36px); background: #1d2327; color: #fff;
				font-size: 12px; padding: 6px 10px; border-radius: 4px; box-shadow: 0 2px 8px rgba(0,0,0,.25); }

			/* Prompt popover */
			.pop { position: fixed; z-index: 3; display: none; pointer-events: auto; width: 340px; background: #fff; color: #1d2327;
				border-radius: 6px; box-shadow: 0 6px 24px rgba(0,0,0,.3); padding: 10px; }
			.target { font: 12px ui-monospace, Consolas, monospace; color: #646970; margin-bottom: 6px;
				overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
			textarea { width: 100%; resize: vertical; border: 1px solid #c3c4c7; border-radius: 4px; padding: 6px; }
			.pop textarea { height: 78px; }
			.row { display: flex; gap: 8px; justify-content: flex-end; margin-top: 8px; align-items: center; }
			.hint { margin-right: auto; color: #646970; font-size: 11px; }
			.btn { border: 0; border-radius: 4px; width: 32px; height: 30px; font-size: 15px; line-height: 30px; padding: 0; cursor: pointer; }
			.btn.send { background: ${ACCENT}; color: #fff; }
			.btn.cancel { background: #f0f0f1; color: #1d2327; }

			/* Claude's highlight */
			.flash { position: fixed; display: none; z-index: 2; border: 3px solid #d63638; border-radius: 3px;
				box-shadow: 0 0 0 4px rgba(214,54,56,.25); animation: pulse 1s ease-in-out 3; }
			.flash span { position: absolute; left: -3px; bottom: 100%; margin-bottom: 6px; max-width: 320px; background: #d63638; color: #fff;
				font-size: 12px; padding: 3px 8px; border-radius: 3px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
			@keyframes pulse { 50% { box-shadow: 0 0 0 10px rgba(214,54,56,.1); } }

			/* Side panel: one annotation at a time, slides in from the right. */
			/* Sway in (the kimai tracker's offside panel, after osmo.supply): pivot on the
			   bottom centre and rotate while sliding, like a door swinging open. */
			.panel { position: fixed; top: 0; right: 0; z-index: 5; width: min(420px, 100%); height: 100%; padding: 14px;
				pointer-events: none; transform-origin: 50% 100%; transform: rotate(6deg) translate(105%);
				transition: transform .75s cubic-bezier(.625,.05,0,1); }
			.panel.open { transform: rotate(0deg) translate(0%); }
			@media (prefers-reduced-motion: reduce) { .panel { transform: translate(105%); transition-duration: .2s; } }
			.tile { pointer-events: auto; height: 100%; display: flex; flex-direction: column; overflow: hidden;
				background: #fff; color: #1d2327; border-radius: 16px; box-shadow: 0 10px 40px rgba(0,0,0,.28); }
			.head { display: flex; align-items: center; gap: 8px; padding: 12px 14px; border-bottom: 1px solid #f0f0f1; }
			.num { font-weight: 700; }
			.chip { color: #fff; font-size: 11px; font-weight: 600; padding: 2px 9px; border-radius: 10px; }
			.round { margin-left: auto; width: 32px; height: 32px; border: 0; border-radius: 50%; background: #f0f0f1; cursor: pointer; font-size: 14px; }
			.body { flex: 1; overflow: auto; padding: 14px; transition: opacity .25s; }
			.body.fade { opacity: 0; }
			.shot { display: grid; place-items: center; min-height: 70px; max-height: 240px; overflow: hidden; border-radius: 10px;
				background: #f6f7f7; color: #646970; font-size: 12px; }
			.shot img { max-width: 100%; max-height: 240px; object-fit: contain; display: block; }
			.prompt { font-size: 19px; font-weight: 650; line-height: 1.25; margin: 14px 0 6px; }
			.where { font: 12px ui-monospace, Consolas, monospace; color: #646970; word-break: break-all; }
			.agent { font-size: 12px; color: #646970; }
			.links { display: flex; flex-direction: column; gap: 6px; margin-top: 12px; }
			.links:empty { display: none; }
			.link { text-align: left; border: 1px solid #dcdcde; background: #fff; color: inherit; border-radius: 8px; padding: 7px 10px;
				font: inherit; font-size: 13px; cursor: pointer; }
			.link:disabled { cursor: default; }
			.link.conflicts { border-color: #d63638; background: #fcf0f1; }
			.link small { display: block; color: #646970; margin-top: 2px; }
			.msgs { display: flex; flex-direction: column; gap: 8px; margin-top: 16px; }
			.msg { max-width: 90%; padding: 8px 11px; border-radius: 12px; white-space: pre-wrap; }
			.msg small { display: block; font-size: 11px; opacity: .65; margin-bottom: 2px; }
			.msg.claude { align-self: flex-start; background: #f0f6fc; }
			.msg.user { align-self: flex-end; background: ${ACCENT}; color: #fff; }
			.ticks { display: inline-flex; margin-left: 6px; vertical-align: 1px; }
			.ticks svg { width: 16px; height: 11px; fill: none; stroke: currentColor; stroke-width: 1.6; stroke-linecap: round; stroke-linejoin: round; }
			.msg .ticks { float: right; margin: 5px 0 -3px 10px; opacity: .6; }
			.msg .ticks.read { opacity: 1; }
			.prompt .ticks { color: #8c8f94; }
			.prompt .ticks.read { color: ${ACCENT}; }
			.empty { color: #646970; font-size: 13px; margin-top: 16px; }
			.review { display: none; gap: 8px; padding: 10px 14px; border-top: 1px solid #f0f0f1; }
			.review.show { display: flex; }
			.review button { flex: 1; height: 36px; border: 0; border-radius: 8px; cursor: pointer; font-weight: 600; }
			.review .ok { background: #00a32a; color: #fff; }
			.review .undo { background: #f0f0f1; color: #1d2327; }
			.reply { display: flex; gap: 8px; align-items: flex-end; padding: 10px 14px; border-top: 1px solid #f0f0f1; }
			.reply textarea { height: 54px; }
			.foot { display: flex; align-items: center; justify-content: space-between; padding: 10px 14px; border-top: 1px solid #f0f0f1; }
			.arrow { width: 34px; height: 34px; border: 0; border-radius: 50%; cursor: pointer; background: #1d2327; color: #fff; font-size: 16px; }
			.arrow.prev { background: #f0f0f1; color: #1d2327; }
			.arrow:disabled { opacity: .3; cursor: default; }
			.dots { display: flex; gap: 7px; flex-wrap: wrap; justify-content: center; }
			.dot { width: 10px; height: 10px; padding: 0; border: 0; border-radius: 50%; cursor: pointer; background: #c3c4c7; }
			.dot.on { background: #1d2327; }
		</style>
		<div class="layer"></div><div class="hover"></div><div class="box"></div><div class="badge"></div>
		<div class="flash"><span></span></div>
		<div class="dock">
			<button class="fab" data-tip="Draw a box or click an element (Alt+A)">✎ Annotate</button>
			<button class="icon chat"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 3h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H9l-5 4v-4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z"/></svg><span class="count" aria-hidden="true"></span></button>
			<button class="icon live" aria-label="Live reload"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 4a8 8 0 0 1 7.4 5H17v2h6V5h-2v2.4A10 10 0 0 0 2 12h2a8 8 0 0 1 8-8zm8 8a8 8 0 0 1-14.9 4H7v-2H1v6h2v-2.4A10 10 0 0 0 22 12h-2z"/></svg></button>
			<button class="icon trash" aria-label="Delete the annotations on this page"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M9 3h6l1 2h4v2H4V5h4l1-2zM6 9h12l-1 12H7L6 9zm4 2v8h2v-8h-2zm4 0v8h2v-8h-2z"/></svg></button>
			<div class="tip"></div>
		</div>
		<div class="toast"></div>
		<div class="pop"><div class="target"></div><textarea placeholder="What should change here?"></textarea>
			<div class="row"><span class="hint">Alt+arrows adjust · Ctrl+Enter sends</span><button class="btn cancel" title="Cancel (Esc)" aria-label="Cancel">✕</button><button class="btn send" title="Send to Claude (Ctrl+Enter)" aria-label="Send to Claude">➤</button></div></div>
		<div class="panel" role="dialog" aria-label="Annotation">
			<div class="tile">
				<div class="head"><span class="num"></span><span class="chip"></span><span class="agent"></span><button class="round close" aria-label="Close (Esc)">✕</button></div>
				<div class="body">
					<div class="shot"></div>
					<div class="prompt"></div>
					<div class="where"></div>
					<div class="links"></div>
					<div class="msgs"></div>
				</div>
				<div class="review"><button class="ok" title="Accept the change; the pin is finished">✓ Looks good</button><button class="undo" title="Ask Claude to revert the change">↶ Undo</button></div>
				<div class="reply"><textarea placeholder="Reply to Claude…"></textarea><button class="btn send" aria-label="Send reply (Ctrl+Enter)" title="Send reply (Ctrl+Enter)">➤</button></div>
				<div class="foot"><button class="arrow prev" aria-label="Previous annotation">←</button><div class="dots"></div><button class="arrow next" aria-label="Next annotation">→</button></div>
			</div>
		</div>`;
		const pinStyle = `<style>
			.pin { position: absolute; pointer-events: auto; cursor: pointer; transform: translate(-50%, -50%); min-width: 24px; height: 24px;
				border-radius: 12px; background: ${ACCENT}; color: #fff; font: 600 12px/24px sans-serif; text-align: center; padding: 0 6px;
				box-shadow: 0 1px 4px rgba(0,0,0,.4); transition: transform .15s; }
			.pin:hover { transform: translate(-50%, -50%) scale(1.15); }
			.outline { position: absolute; border: 2px solid ${ACCENT}; pointer-events: none; }
			.outline.done { opacity: .5; }
			.outline.approved { display: none; }
			.pin.approved { opacity: .6; }
			/* A pin an agent linked as conflicting with another: needs the user's call. */
			.pin.conflict { box-shadow: 0 0 0 3px #fff, 0 0 0 5px #d63638; }
			${statusCss}
		</style>`;

		const $ = (s) => root.querySelector(s);
		const layer = $('.layer'), box = $('.box'), hover = $('.hover'), badge = $('.badge');
		const fab = $('.fab'), chat = $('.chat'), count = $('.chat .count'), live = $('.live'), trash = $('.trash'), tip = $('.tip'), toast = $('.toast'), dock = $('.dock');
		const pop = $('.pop'), target = $('.target'), text = $('.pop textarea');
		const panel = $('.panel'), body = $('.body'), replyText = $('.reply textarea');
		let active = false, start = null, sel = null, cycle = null;
		let pinList = [], panelId = null, armed = null, liveOn = true, sending = null;
		const images = new Map();

		const own = (el) => el === ui || el === pinsHost;
		const show = (el, r) => Object.assign(el.style, { display: 'block', left: r.x + 'px', top: r.y + 'px', width: r.width + 'px', height: r.height + 'px' });
		const rectOf = (el) => { const b = dom.box(el); return { x: b.left, y: b.top, width: b.width, height: b.height }; };
		const stackAt = (x, y) => document.elementsFromPoint(x, y).filter((el) => !own(el) && el !== html);
		const elementAt = (x, y) => stackAt(x, y)[0] || document.body;
		const plural = (n) => `${n} annotation${n === 1 ? '' : 's'}`;
		const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));

		// Live reload waits while the user is typing, or a prompt is on its way
		// to the server, so a reload never eats a prompt or a reply draft.
		function updateBusy() {
			const busy = !!sel || !!sending || (!!panelId && replyText.value.trim() !== '');
			// Read by the server in this world, before it reloads the page.
			globalThis.__annotateBusy = busy;
		}

		function label(el) {
			const id = dom.attr(el, 'id');
			if (id) return dom.name(el) + '#' + id;
			const cls = [...dom.classes(el)].filter((c) => !/^wp-container-|^is-layout-/.test(c)).slice(0, 2);
			return dom.name(el) + (cls.length ? '.' + cls.join('.') : '');
		}

		function setActive(on) {
			active = on;
			// Annotate mode survives a live reload.
			try { if (on) sessionStorage.setItem('annotate-active', '1'); else sessionStorage.removeItem('annotate-active'); } catch { /* storage blocked */ }
			fab.classList.toggle('on', on);
			dock.classList.toggle('up', on || !!armed);
			fab.textContent = on ? '✕ Stop annotating' : '✎ Annotate';
			layer.style.display = on ? 'block' : 'none';
			if (!on) { hover.style.display = box.style.display = pop.style.display = badge.style.display = 'none'; sel = cycle = null; updateBusy(); }
		}

		// What the user boxed in: the text, images and controls that sit inside the
		// rectangle (by their rendered extent, not their block box, which is often
		// much wider than the text), reduced to their closest common parent.
		function elementFor(r) {
			const within = (b) => b.width > 0 && b.height > 0 && b.left >= r.x - 6 && b.top >= r.y - 6
				&& b.right <= r.x + r.width + 6 && b.bottom <= r.y + r.height + 6;
			const found = [];
			const range = document.createRange();
			const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
			for (let n = walker.nextNode(); n; n = walker.nextNode()) {
				if (!n.textContent.trim()) continue;
				range.selectNodeContents(n);
				if (within(range.getBoundingClientRect())) found.push(n.parentElement);
			}
			document.body.querySelectorAll('img,svg,video,canvas,iframe,input,button,select,textarea').forEach((el) => {
				if (within(dom.box(el))) found.push(el);
			});
			if (found.length) {
				let common = found[0];
				while (common !== document.body && !found.every((el) => dom.contains(common, el))) common = dom.parent(common);
				return common;
			}
			// Nothing fits inside (e.g. part of a paragraph boxed loosely): the deepest
			// element at the centre that covers most of the box.
			const area = r.width * r.height;
			const coverage = (b) => {
				const w = Math.min(b.right, r.x + r.width) - Math.max(b.left, r.x);
				const h = Math.min(b.bottom, r.y + r.height) - Math.max(b.top, r.y);
				return w > 0 && h > 0 ? (w * h) / area : 0;
			};
			let el = elementAt(r.x + r.width / 2, r.y + r.height / 2);
			while (el && dom.parent(el) && el !== document.body && coverage(dom.box(el)) < 0.7) el = dom.parent(el);
			return el;
		}

		// The shortest path from the element up that matches it and nothing else,
		// so the pin, the server's inspect and Claude all find the same element.
		function selectorFor(target) {
			// One match, and it is the element that was picked.
			const alone = (s) => { try { const all = document.querySelectorAll(s); return all.length === 1 && all[0] === target; } catch { return false; } };
			const parts = [];
			for (let el = target; el && el !== document.body && el !== html; el = dom.parent(el)) {
				// An id names an element only when the page uses it once (a template
				// loop repeats ids). getAttribute: el.id can be a form control named "id".
				const id = dom.attr(el, 'id');
				let part = id && document.querySelectorAll('#' + CSS.escape(id)).length === 1 ? '#' + CSS.escape(id) : '';
				if (!part) {
					part = CSS.escape(dom.name(el));
					const cls = [...dom.classes(el)].filter((c) => !/^wp-container-|^is-layout-/.test(c)).slice(0, 2);
					if (cls.length) part += '.' + cls.map((c) => CSS.escape(c)).join('.');
					const parent = dom.parent(el);
					const same = parent ? [...dom.children(parent)].filter((s) => dom.name(s) === dom.name(el)) : [];
					if (same.length > 1) part += ':nth-of-type(' + (same.indexOf(el) + 1) + ')';
				}
				parts.unshift(part);
				if (alone(parts.join(' > '))) return parts.join(' > ');
			}
			// Every step down from <body>, each with its place among its siblings.
			return ['body', ...parts].join(' > ');
		}

		// ── Selecting and prompting ─────────────────────────────────────────
		function openPrompt(el, rect, mode) {
			// The scroll position at selection: an area follows the page if it scrolls.
			sel = { el, rect, mode, sx: scrollX, sy: scrollY };
			cycle = null;
			show(box, rect);
			hover.style.display = badge.style.display = 'none';
			target.textContent = label(el);
			const left = Math.min(Math.max(8, rect.x), innerWidth - 350);
			const top = rect.y + rect.height + 160 < innerHeight ? rect.y + rect.height + 8 : Math.max(8, rect.y - 160);
			Object.assign(pop.style, { display: 'block', left: left + 'px', top: top + 'px' });
			text.value = '';
			text.focus();
			updateBusy();
		}

		// Alt+arrows: move the pick to the parent, first child or a sibling.
		function adjust(key) {
			const el = sel.el;
			const next = { ArrowUp: dom.parent(el), ArrowDown: dom.first(el),
				ArrowLeft: dom.before(el), ArrowRight: dom.after(el) }[key];
			if (!next || next === html || own(next)) return;
			sel.el = next;
			target.textContent = label(next);
			if (sel.mode === 'element') { sel.rect = rectOf(next); show(box, sel.rect); }
			else show(hover, rectOf(next));
		}

		layer.addEventListener('pointerdown', (e) => {
			if (sel) return;
			start = { x: e.clientX, y: e.clientY };
			layer.setPointerCapture(e.pointerId);
		});
		layer.addEventListener('pointermove', (e) => {
			if (sel) return;
			if (start) {
				show(box, { x: Math.min(start.x, e.clientX), y: Math.min(start.y, e.clientY), width: Math.abs(e.clientX - start.x), height: Math.abs(e.clientY - start.y) });
				return;
			}
			if (cycle && Math.hypot(e.clientX - cycle.x, e.clientY - cycle.y) <= 4) return;
			cycle = null;
			badge.style.display = 'none';
			show(hover, rectOf(elementAt(e.clientX, e.clientY)));
		});
		layer.addEventListener('pointerup', (e) => {
			if (!start || sel) return;
			const r = { x: Math.min(start.x, e.clientX), y: Math.min(start.y, e.clientY), width: Math.abs(e.clientX - start.x), height: Math.abs(e.clientY - start.y) };
			start = null;
			box.style.display = 'none';
			// Both sides: a click that slid a few pixels is a click, not a sliver of area.
			if (r.width >= 6 && r.height >= 6) { openPrompt(elementFor(r), r, 'area'); return; }
			if (e.ctrlKey || e.metaKey) {
				// Ctrl+click: step through the elements stacked under the cursor.
				if (!cycle || Math.hypot(e.clientX - cycle.x, e.clientY - cycle.y) > 4) cycle = { x: e.clientX, y: e.clientY, stack: stackAt(e.clientX, e.clientY), i: 0 };
				else cycle.i = (cycle.i + 1) % cycle.stack.length;
				const el = cycle.stack[cycle.i];
				show(hover, rectOf(el));
				badge.textContent = `Layer ${cycle.i + 1}/${cycle.stack.length} · ${label(el)} · click to pick`;
				Object.assign(badge.style, { display: 'block', left: e.clientX + 12 + 'px', top: e.clientY + 12 + 'px' });
				return;
			}
			const el = cycle ? cycle.stack[cycle.i] : elementAt(e.clientX, e.clientY);
			openPrompt(el, rectOf(el), 'element');
		});

		function cancel() {
			sel = null;
			box.style.display = pop.style.display = hover.style.display = 'none';
			updateBusy();
		}

		// What was sent and is not confirmed yet. It goes back into the prompt box
		// when the server could not keep it, or does not answer.
		let unconfirmed = null;

		function sendPrompt() {
			const prompt = text.value.trim();
			if (!prompt || !sel) return;
			const { mode, el } = sel;
			const rect = selRect();
			const ref = 'r' + Date.now();
			const payload = {
				ref, prompt, mode, rect,
				url: location.href, title: dom.title(document).slice(0, 300).toWellFormed(),
				scroll_x: scrollX, scroll_y: scrollY,
				viewport_width: innerWidth, viewport_height: innerHeight, device_pixel_ratio: devicePixelRatio,
				selector: selectorFor(el),
				// toWellFormed: a cut through an emoji would leave half a surrogate pair,
				// which the server can't parse, and the annotation would be lost.
				html: dom.html(el).slice(0, 3000).toWellFormed(),
				text: dom.text(el).trim().slice(0, 500).toWellFormed(),
				source: sourceFor(el),
				styles: stylesFor(el),
			};
			unconfirmed = { ref, prompt, sel: { el, mode, rect } };
			// Busy until the server has it (ack), so a reload can't land mid-capture.
			sending = setTimeout(() => back('annotate did not answer. Your prompt is back: send it again.'), 4000);
			cancel();
			// Hide the whole overlay so the screenshot shows the page as the user saw it.
			ui.style.display = pinsHost.style.display = 'none';
			requestAnimationFrame(() => requestAnimationFrame(() => send(payload)));
		}

		// The overlay comes back after a send. With a reason, the annotation was
		// not kept (the server said so, or said nothing): the prompt is put back
		// in its box as the user typed it.
		function back(why) {
			clearTimeout(sending);
			sending = null;
			ui.style.display = pinsHost.style.display = '';
			if (why && unconfirmed && !sel) {
				const { el, rect, mode } = unconfirmed.sel;
				openPrompt(el, rect, mode);
				text.value = unconfirmed.prompt;
				say(why, 8000);
			}
			updateBusy();
		}

		// ── Pins and the side panel ─────────────────────────────────────────
		// ── Pins and the side panel ─────────────────────────────────────────
		function renderPins() {
			// After a reload the overlay starts before the server sends the pins;
			// "no pins yet" must not read as "this pin was deleted".
			if (!Array.isArray(state.pins)) return;
			pinList = state.pins;
			placePins();
			updateTrash();
			updateChat();
			panelForPins();
		}

		// Pins follow their element (sticky headers, inner scrollers, layout
		// changes): placed again on scroll and resize, once per frame.
		function placePins() {
			pins.innerHTML = pinStyle;
			pinList.forEach((p) => {
				let r = { x: p.x, y: p.y, width: p.width, height: p.height };
				if (p.mode === 'element') {
					try {
						const el = document.querySelector(p.selector);
						const b = el && dom.box(el);
						// A hidden element (closed menu, other tab) has no box: keep the stored spot.
						if (b && (b.width || b.height)) r = { x: b.left + scrollX, y: b.top + scrollY, width: b.width, height: b.height };
					} catch { /* invalid selector: keep the stored position */ }
				}
				const outline = document.createElement('div');
				outline.className = `outline ${p.status}`;
				Object.assign(outline.style, { left: r.x + 'px', top: r.y + 'px', width: r.width + 'px', height: r.height + 'px' });
				const pin = document.createElement('div');
				pin.className = `pin ${p.status}${(p.links || []).some((l) => l.relation === 'conflicts') ? ' conflict' : ''}`;
				pin.textContent = String(p.n);
				pin.title = `${STATUS[p.status]?.label || p.status}: ${p.prompt}`;
				Object.assign(pin.style, { left: r.x + 'px', top: r.y + 'px' });
				pin.addEventListener('click', () => openPanel(p.id));
				pins.append(outline, pin);
			});
		}
		let placing = 0;
		const schedulePlace = () => { if (!placing) placing = requestAnimationFrame(() => { placing = 0; placePins(); }); };

		// The selection as it sits in the viewport now: an area keeps its place on
		// the page when the page scrolls, an element is measured again.
		function selRect() {
			if (sel.mode === 'element') return rectOf(sel.el);
			return { ...sel.rect, x: sel.rect.x - (scrollX - sel.sx), y: sel.rect.y - (scrollY - sel.sy) };
		}

		function panelForPins() {
			if (panelId) {
				if (pinList.some((p) => p.id === panelId)) {
					renderPanel();
					if (!panel.classList.contains('open')) {
						// Restored after a reload: appear in place, no slide-in.
						panel.style.transition = 'none';
						panel.classList.add('open');
						void panel.offsetWidth;
						panel.style.transition = '';
					}
				} else closePanel();
			}
		}

		function openPanel(id) {
			panelId = id;
			try { sessionStorage.setItem('annotate-panel', id); } catch { /* storage blocked */ }
			renderPanel();
			panel.classList.add('open');
		}

		function closePanel() {
			panelId = null;
			try { sessionStorage.removeItem('annotate-panel'); } catch { /* storage blocked */ }
			panel.classList.remove('open');
			updateBusy();
		}

		function step(delta) {
			const i = pinList.findIndex((p) => p.id === panelId);
			if (i < 0 || pinList.length < 2) return;
			body.classList.add('fade');
			setTimeout(() => {
				panelId = pinList[(i + delta + pinList.length) % pinList.length].id;
				try { sessionStorage.setItem('annotate-panel', panelId); } catch { /* storage blocked */ }
				renderPanel();
				body.classList.remove('fade');
			}, 180);
		}

		// ✓ the message is saved; ✓✓ an agent picked the pin up with it (read).
		const ticks = (read) => {
			const say = read ? 'Read by Claude' : 'Received';
			return `<span class="ticks${read ? ' read' : ''}" role="img" title="${say}" aria-label="${say}"><svg viewBox="0 0 16 11">`
				+ `<path d="M1.5 6l3 3.2L11 1.8"/>${read ? '<path d="M7.8 8.8l.4.4L14.7 1.8"/>' : ''}</svg></span>`;
		};

		function renderPanel() {
			const p = pinList.find((x) => x.id === panelId);
			if (!p) return;
			const status = STATUS[p.status] || { label: p.status };
			$('.num').textContent = `#${p.n}`;
			const chip = $('.chip');
			chip.className = `chip ${p.status}`;
			chip.textContent = status.label;
			$('.prompt').textContent = p.prompt;
			$('.prompt').insertAdjacentHTML('beforeend', ticks(p.read));
			$('.where').textContent = p.where || p.selector;
			$('.agent').textContent = p.agent || '';
			// Linked pins on this page are buttons that open their panel.
			$('.links').innerHTML = (p.links || []).map((l) => `<button class="link ${esc(l.relation)}" ${l.n ? `data-id="${esc(l.id)}"` : 'disabled'}>`
				+ `${LINKS[l.relation] || esc(l.relation)} ${l.n ? '#' + l.n : esc(l.id)}${l.prompt ? ': ' + esc(l.prompt) : ''}`
				+ `${l.note ? `<small>${esc(l.note)}</small>` : ''}</button>`).join('');
			const shot = $('.shot');
			if (images.has(p.id)) {
				// Built as an element: the source string must never become markup.
				const img = document.createElement('img');
				img.alt = 'What you selected';
				img.src = images.get(p.id);
				shot.replaceChildren(img);
			}
			else if (p.image === false) shot.textContent = 'No screenshot: the area was too large to capture, or the capture failed.';
			else { shot.textContent = 'Loading screenshot…'; send({ type: 'image', id: p.id }); }
			const msgs = p.messages || [];
			$('.msgs').innerHTML = msgs.length
				? msgs.map((m) => `<div class="msg ${m.from === 'user' ? 'user' : 'claude'}"><small>${m.from === 'user' ? 'You' : 'Claude'}</small>${{ undo: '↶ ', approve: '✓ ' }[m.action] || ''}${esc(m.text)}`
					// An approval asks nothing of Claude: no ticks.
					+ `${m.from === 'user' && m.action !== 'approve' ? ticks(!!m.read_at) : ''}</div>`).join('')
				: `<div class="empty">${p.status === 'open' ? 'Waiting for Claude to pick this up.' : 'No messages yet.'}</div>`;
			replyText.placeholder = p.status === 'waiting' ? 'Answer Claude…' : 'Reply to Claude…';
			// Done means "Claude thinks it's done": the user accepts it or asks for an undo.
			$('.review').classList.toggle('show', p.status === 'done');
			$('.dots').innerHTML = pinList.map((x) => `<button class="dot${x.id === p.id ? ' on' : ''}" data-id="${esc(x.id)}" aria-label="Annotation ${x.n}"></button>`).join('');
			$('.arrow.prev').disabled = $('.arrow.next').disabled = pinList.length < 2;
		}

		function sendReply() {
			const reply = replyText.value.trim();
			if (!reply || !panelId) return;
			send({ type: 'reply', id: panelId, text: reply });
			replyText.value = '';
			updateBusy();
		}

		$('.close').addEventListener('click', closePanel);
		$('.arrow.prev').addEventListener('click', () => step(-1));
		$('.arrow.next').addEventListener('click', () => step(1));
		$('.dots').addEventListener('click', (e) => { const id = e.target.dataset?.id; if (id) openPanel(id); });
		$('.links').addEventListener('click', (e) => { const id = e.target.closest('.link')?.dataset.id; if (id) openPanel(id); });
		$('.reply .send').addEventListener('click', sendReply);
		$('.review .ok').addEventListener('click', () => panelId && send({ type: 'approve', id: panelId }));
		$('.review .undo').addEventListener('click', () => panelId && send({ type: 'undo', id: panelId }));

		// ── Dock: annotate, pins that need you, live reload, trash ──────────
		function updateTrash() {
			trash.disabled = pinList.length === 0;
			trash.dataset.tip = pinList.length ? `Delete all ${plural(pinList.length)} on this page` : 'No annotations on this page';
		}
		// The pins that need you: Claude asked you something (purple) or finished
		// a change for you to check (green). Questions first, then by number.
		const needsYou = () => pinList
			.filter((p) => p.status === 'waiting' || p.status === 'done')
			.sort((a, b) => (a.status === 'waiting' ? 0 : 1) - (b.status === 'waiting' ? 0 : 1) || a.n - b.n);
		function updateChat() {
			const list = needsYou();
			const asks = list.filter((p) => p.status === 'waiting').length;
			const checks = list.length - asks;
			count.textContent = list.length > 99 ? '99+' : String(list.length);
			count.classList.toggle('show', list.length > 0);
			chat.disabled = list.length === 0;
			chat.dataset.tip = list.length === 0 ? 'Nothing needs you on this page'
				: [asks && `${asks} question${asks === 1 ? '' : 's'} from Claude`, checks && `${checks} change${checks === 1 ? '' : 's'} to check`]
					.filter(Boolean).join(', ') + ': click to open';
			chat.setAttribute('aria-label', chat.dataset.tip);
			if (!armed && chat.matches(':hover')) tip.textContent = chat.dataset.tip;
		}
		function updateLive() {
			live.classList.toggle('off', !liveOn);
			live.dataset.tip = liveOn ? 'Live reload is on: code changes update this page' : 'Live reload is off';
			// The pointer is still on the button when the new state arrives.
			if (!armed && live.matches(':hover')) tip.textContent = live.dataset.tip;
		}
		function disarm() {
			clearTimeout(armed);
			armed = null;
			trash.classList.remove('armed');
			dock.classList.toggle('up', active);
			tip.classList.remove('show');
		}
		for (const button of [fab, chat, live, trash]) {
			button.addEventListener('mouseenter', () => { if (!armed) { tip.textContent = button.dataset.tip; tip.classList.add('show'); } });
			button.addEventListener('mouseleave', () => { if (!armed) tip.classList.remove('show'); });
		}
		fab.addEventListener('click', () => setActive(!active));
		chat.addEventListener('click', () => { const first = needsYou()[0]; if (first) openPanel(first.id); });
		live.addEventListener('click', () => send({ type: 'live', on: !liveOn }));
		// Trash: deletes every annotation on this page. Two clicks, so a stray one does nothing.
		trash.addEventListener('click', () => {
			if (!pinList.length) return;
			if (!armed) {
				trash.classList.add('armed');
				dock.classList.add('up');
				tip.textContent = `Click again to delete ${plural(pinList.length)}`;
				tip.classList.add('show');
				armed = setTimeout(disarm, 4000);
				return;
			}
			disarm();
			send({ type: 'clear', url: location.href });
		});
		$('.pop .cancel').addEventListener('click', cancel);
		$('.pop .send').addEventListener('click', sendPrompt);
		// Keys and typed text reach the overlay here and nowhere else: see the
		// listeners at the top of this file. `mine`: typed in the overlay.
		keys = (e, mine) => {
			const at = mine ? root.activeElement : null;
			if (e.type === 'input' && at === replyText) updateBusy();
			if (e.type !== 'keydown') return;
			// e.code: on macOS Option+A types "å", so e.key is never "a" there. In the
			// prompt or the reply box that "å" is a letter, and not the shortcut.
			const letter = (at === text || at === replyText) && e.key.toLowerCase() !== 'a';
			if (e.altKey && e.code === 'KeyA' && !letter) { e.preventDefault(); setActive(!active); }
			if (e.key === 'Escape' && !sel && (panelId || active)) {
				// Ours: don't let it close a page dialog too.
				e.preventDefault();
				if (panelId) closePanel(); else setActive(false);
			}
			const sends = e.key === 'Enter' && (e.ctrlKey || e.metaKey);
			if (at === text) {
				if (sends) sendPrompt();
				// preventDefault: inside a page's modal dialog, Escape would also close the dialog.
				else if (e.key === 'Escape') { e.preventDefault(); cancel(); }
				else if (e.altKey && e.key.startsWith('Arrow')) { e.preventDefault(); adjust(e.key); }
			}
			if (at === replyText && sends) sendReply();
		};
		// Focus and clicks inside the overlay are its own: the page's handlers on
		// the way back up (click-outside, focus tracking) must not see them.
		for (const type of ['focusin', 'focusout', 'pointerdown', 'pointerup', 'mousedown', 'mouseup', 'click', 'dblclick']) {
			root.addEventListener(type, (e) => e.stopPropagation());
			pins.addEventListener(type, (e) => e.stopPropagation());
		}

		// ── Messages from the server ────────────────────────────────────────
		let toastTimer;
		function say(message, ms = 2500) {
			toast.textContent = message;
			toast.style.display = 'block';
			clearTimeout(toastTimer);
			toastTimer = setTimeout(() => { toast.style.display = 'none'; }, ms);
		}
		receive = (name, value) => {
			if (name === 'pins') renderPins();
			if (name === 'live') { liveOn = value === true; updateLive(); }
			if (name === 'ack' && unconfirmed?.ref === value) {
				// Late, after the prompt came back and was left as it was: the pin is there.
				if (!sending && sel && text.value.trim() === unconfirmed.prompt) cancel();
				unconfirmed = null;
				back();
			}
			// The server could not read or keep what the overlay sent.
			if (name === 'failed' && value?.text) {
				if (sending) back(value.text); else say(value.text, 8000);
				unconfirmed = null;
			}
			// Claude's screenshots: keep pins and buttons out of the picture.
			if (name === 'hidden') ui.style.visibility = pinsHost.style.visibility = value ? 'hidden' : '';
			if (name === 'image' && value?.id && typeof value.src === 'string' && value.src.startsWith('data:image/')) {
				images.set(value.id, value.src);
				if (value.id === panelId) renderPanel();
			}
			if (name === 'toast' && value?.text) say(value.text);
			// Claude points at an element ("this one?").
			if (name === 'highlight' && value?.selector) {
				let el = null;
				try { el = document.querySelector(value.selector); } catch { /* not a selector */ }
				const flash = $('.flash');
				if (el) {
					show(flash, rectOf(el));
					flash.firstElementChild.textContent = value.message || 'Claude means this';
					clearTimeout(flash.timer);
					flash.timer = setTimeout(() => { flash.style.display = 'none'; }, 6000);
				}
			}
		};

		let resizeTimer;
		addEventListener('resize', () => { clearTimeout(resizeTimer); resizeTimer = setTimeout(renderPins, 150); });
		addEventListener('scroll', () => {
			schedulePlace();
			if (sel && sel.mode === 'area') show(box, selRect());
		}, { capture: true, passive: true });
		new ResizeObserver(schedulePlace).observe(document.body);

		// A native modal dialog (showModal) makes everything outside it inert,
		// the overlay included, so while one is open the overlay's host lives
		// inside it. The host is a popover: moving it hides it, so it is shown
		// again, which also puts it back on top of the top layer. A page popover
		// opened later would sit above it: raise the overlay again then.
		// (Pins stay in the page and can't be clicked while a modal is open.)
		function raise() {
			try {
				if (ui.matches(':popover-open')) ui.hidePopover();
				ui.showPopover();
			} catch { /* no popover support */ }
		}
		function placeHost() {
			const modal = [...document.querySelectorAll('dialog')].filter((d) => d.matches(':modal')).at(-1);
			const home = modal || html;
			if (ui.parentNode !== home) {
				home.append(ui);
				raise();
			} else if (!ui.matches(':popover-open')) raise();
		}
		let placingHost = 0;
		const scheduleHost = () => { if (!placingHost) placingHost = requestAnimationFrame(() => { placingHost = 0; placeHost(); }); };
		// A dialog opening or closing (its open attribute), or removed while open
		// (the host goes with it), and page popovers toggling.
		new MutationObserver(scheduleHost).observe(html, { subtree: true, childList: true, attributes: true, attributeFilter: ['open'] });
		document.addEventListener('toggle', (e) => { if (e.target !== ui && e.newState === 'open') raise(); }, true);

		if ('live' in state) liveOn = state.live === true;
		updateLive();
		updateTrash();
		updateChat();
		renderPins();
		// Keep the panel open across reloads (live reload), so Claude's reply shows up in place.
		let reopen = null;
		try { reopen = sessionStorage.getItem('annotate-panel'); } catch { /* storage blocked */ }
		if (reopen) { panelId = reopen; renderPins(); }
		let wasActive = null;
		try { wasActive = sessionStorage.getItem('annotate-active'); } catch { /* storage blocked */ }
		if (wasActive) setActive(true);
	}

	if (document.documentElement && document.body) boot();
	else addEventListener('DOMContentLoaded', boot, { once: true });
})();
