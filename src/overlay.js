// Annotate overlay. Injected by the annotate MCP server into every page of its
// browser window, in an isolated script world, so the page's own scripts can't
// see it. Drag = select an area, click = select an element, then type a prompt.
// Ctrl+click cycles through stacked elements; Alt+arrows adjust the pick.
(() => {
	if (window.__annotateLoaded) return;
	window.__annotateLoaded = true;

	const ACCENT = '#2271b1';
	const AMBER = '#dba617';
	const GREEN = '#00a32a';
	const STYLE_PROPS = ['display', 'position', 'width', 'height', 'margin', 'padding', 'font-family', 'font-size',
		'font-weight', 'line-height', 'color', 'background-color', 'border', 'border-radius', 'gap', 'text-align'];

	function boot() {
		const ui = document.createElement('div');
		ui.style.cssText = 'all:initial;position:fixed;inset:0;z-index:2147483647;pointer-events:none;';
		const pinsHost = document.createElement('div');
		pinsHost.style.cssText = 'all:initial;position:absolute;left:0;top:0;width:0;height:0;z-index:2147483646;pointer-events:none;';
		document.documentElement.append(pinsHost, ui);

		const root = ui.attachShadow({ mode: 'closed' });
		const pins = pinsHost.attachShadow({ mode: 'closed' });
		root.innerHTML = `<style>
			* { box-sizing: border-box; font: 14px/1.4 -apple-system, "Segoe UI", Roboto, sans-serif; }
			.layer { position: fixed; inset: 0; cursor: crosshair; display: none; pointer-events: auto; z-index: 1; }
			/* The dock sits above the drawing layer, or the layer would swallow its clicks. */
			.dock { position: fixed; z-index: 2; right: 18px; bottom: 18px; display: flex; pointer-events: auto;
				border-radius: 20px; box-shadow: 0 2px 10px rgba(0,0,0,.25); }
			.dock button { border: 0; background: ${ACCENT}; color: #fff; cursor: pointer; height: 38px; }
			.dock .fab { border-radius: 20px 0 0 20px; padding: 0 16px; }
			.dock .fab.on { background: #d63638; }
			.dock .trash { width: 42px; border-radius: 0 20px 20px 0; border-left: 1px solid rgba(255,255,255,.35); display: grid; place-items: center; }
			.dock .trash svg { width: 17px; height: 17px; fill: currentColor; }
			.dock .trash:disabled { cursor: default; opacity: .6; }
			.dock .trash.armed { background: #d63638; }
			.tip { position: absolute; right: 0; bottom: calc(100% + 10px); display: none; white-space: nowrap; background: #1d2327;
				color: #fff; font-size: 12px; padding: 5px 9px; border-radius: 4px; }
			.tip::after { content: ''; position: absolute; right: 15px; top: 100%; border: 6px solid transparent; border-top-color: #1d2327; }
			.trash:hover + .tip, .trash:focus-visible + .tip, .tip.show { display: block; }
			.box, .hover { position: fixed; display: none; z-index: 1; border: 2px dashed ${ACCENT}; background: rgba(34,113,177,.08); }
			.hover { border-style: solid; border-width: 1px; }
			.badge { position: fixed; display: none; z-index: 4; background: #1d2327; color: #fff; font-size: 12px; padding: 2px 7px; border-radius: 3px; }
			.pop { position: fixed; z-index: 3; display: none; pointer-events: auto; width: 340px; background: #fff; color: #1d2327;
				border-radius: 6px; box-shadow: 0 6px 24px rgba(0,0,0,.3); padding: 10px; }
			.pop .target { font: 12px ui-monospace, Consolas, monospace; color: #646970; margin-bottom: 6px;
				overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
			.pop textarea { width: 100%; height: 78px; resize: vertical; border: 1px solid #c3c4c7; border-radius: 4px; padding: 6px; }
			.pop .row { display: flex; gap: 8px; justify-content: flex-end; margin-top: 8px; align-items: center; }
			.pop .hint { margin-right: auto; color: #646970; font-size: 11px; }
			.pop button { border: 0; border-radius: 4px; width: 32px; height: 30px; font-size: 15px; line-height: 30px; padding: 0; cursor: pointer; }
			.pop .send { background: ${ACCENT}; color: #fff; }
			.pop .cancel { background: #f0f0f1; color: #1d2327; }
			.flash { position: fixed; display: none; z-index: 2; border: 3px solid #d63638; border-radius: 3px;
				box-shadow: 0 0 0 4px rgba(214,54,56,.25); animation: pulse 1s ease-in-out 3; }
			.flash span { position: absolute; left: -3px; bottom: 100%; margin-bottom: 6px; max-width: 320px; background: #d63638; color: #fff;
				font-size: 12px; padding: 3px 8px; border-radius: 3px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
			@keyframes pulse { 50% { box-shadow: 0 0 0 10px rgba(214,54,56,.1); } }
		</style>
		<div class="layer"></div><div class="hover"></div><div class="box"></div><div class="badge"></div><div class="flash"><span></span></div>
		<div class="dock"><button class="fab" title="Alt+A">✎ Annotate</button><button class="trash" aria-label="Delete the annotations on this page"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M9 3h6l1 2h4v2H4V5h4l1-2zM6 9h12l-1 12H7L6 9zm4 2v8h2v-8h-2zm4 0v8h2v-8h-2z"/></svg></button><div class="tip"></div></div>
		<div class="pop"><div class="target"></div><textarea placeholder="What should change here?"></textarea>
			<div class="row"><span class="hint">Alt+arrows adjust · Ctrl+Enter sends</span><button class="cancel" title="Cancel (Esc)" aria-label="Cancel">✕</button><button class="send" title="Send to Claude (Ctrl+Enter)" aria-label="Send to Claude">➤</button></div></div>`;
		const pinStyle = `<style>
			.pin { position: absolute; pointer-events: auto; cursor: default; transform: translate(-50%, -50%); min-width: 24px; height: 24px;
				border-radius: 12px; background: ${ACCENT}; color: #fff; font: 600 12px/24px sans-serif; text-align: center; padding: 0 6px;
				box-shadow: 0 1px 4px rgba(0,0,0,.4); }
			.pin.doing { background: ${AMBER}; } .pin.done { background: ${GREEN}; }
			.outline { position: absolute; border: 2px solid ${ACCENT}; pointer-events: none; }
			.outline.doing { border-color: ${AMBER}; } .outline.done { border-color: ${GREEN}; opacity: .5; }
		</style>`;

		const $ = (s) => root.querySelector(s);
		const fab = $('.fab'), layer = $('.layer'), box = $('.box'), hover = $('.hover'), badge = $('.badge');
		const trash = $('.trash'), tip = $('.tip');
		let pinCount = 0, armed = null;
		const pop = $('.pop'), target = $('.target'), text = $('textarea');
		let active = false, start = null, sel = null, hovered = null, cycle = null;

		const own = (el) => el === ui || el === pinsHost;
		const show = (el, r) => Object.assign(el.style, { display: 'block', left: r.x + 'px', top: r.y + 'px', width: r.width + 'px', height: r.height + 'px' });
		const rectOf = (el) => { const b = el.getBoundingClientRect(); return { x: b.left, y: b.top, width: b.width, height: b.height }; };
		const stackAt = (x, y) => document.elementsFromPoint(x, y).filter((el) => !own(el) && el !== document.documentElement);
		const elementAt = (x, y) => stackAt(x, y)[0] || document.body;

		function label(el) {
			if (el.id) return `${el.localName}#${el.id}`;
			const cls = [...el.classList].filter((c) => !/^wp-container-|^is-layout-/.test(c)).slice(0, 2);
			return el.localName + (cls.length ? '.' + cls.join('.') : '');
		}

		function setActive(on) {
			active = on;
			fab.classList.toggle('on', on);
			fab.textContent = on ? '✕ Stop annotating' : '✎ Annotate';
			layer.style.display = on ? 'block' : 'none';
			if (!on) { hover.style.display = box.style.display = pop.style.display = badge.style.display = 'none'; sel = cycle = null; }
		}

		// What the user boxed in: the text, images and controls that sit inside the
		// rectangle (by their rendered extent, not their block box, which is often
		// much wider than the text), reduced to their closest common parent. When
		// nothing fits inside, the smallest element that contains the rectangle.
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
				if (within(el.getBoundingClientRect())) found.push(el);
			});
			if (found.length) {
				let common = found[0];
				while (common !== document.body && !found.every((el) => common.contains(el))) common = common.parentElement;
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
			while (el && el.parentElement && el !== document.body && coverage(el.getBoundingClientRect()) < 0.7) el = el.parentElement;
			return el;
		}

		function selectorFor(el) {
			const parts = [];
			while (el && el.nodeType === 1 && el !== document.body && parts.length < 6) {
				if (el.id) { parts.unshift('#' + CSS.escape(el.id)); break; }
				let part = el.localName;
				const cls = [...el.classList].filter((c) => !/^wp-container-|^is-layout-/.test(c)).slice(0, 2);
				if (cls.length) part += '.' + cls.map((c) => CSS.escape(c)).join('.');
				const same = el.parentElement ? [...el.parentElement.children].filter((s) => s.localName === el.localName) : [];
				if (same.length > 1) part += `:nth-of-type(${same.indexOf(el) + 1})`;
				parts.unshift(part);
				el = el.parentElement;
			}
			return parts.join(' > ') || 'body';
		}

		// Source hints the site adds as data-annotate-* attributes (nearest first),
		// plus page-level context from <script type="application/json" id="annotate-context">.
		function sourceFor(el) {
			const chain = [];
			for (let e = el; e && e !== document.documentElement; e = e.parentElement) {
				const hint = {};
				for (const a of e.attributes) if (a.name.startsWith('data-annotate-')) hint[a.name.slice(14)] = a.value;
				if (Object.keys(hint).length) chain.push(hint);
			}
			let page = null;
			try { page = JSON.parse(document.getElementById('annotate-context')?.textContent || 'null'); } catch { /* none */ }
			return { chain, page };
		}

		function stylesFor(el) {
			const cs = getComputedStyle(el);
			return Object.fromEntries(STYLE_PROPS.map((p) => [p, cs.getPropertyValue(p)]));
		}

		function openPrompt(el, rect, mode) {
			sel = { el, rect, mode };
			cycle = null;
			show(box, rect);
			hover.style.display = badge.style.display = 'none';
			target.textContent = label(el);
			const left = Math.min(Math.max(8, rect.x), innerWidth - 350);
			const top = rect.y + rect.height + 160 < innerHeight ? rect.y + rect.height + 8 : Math.max(8, rect.y - 160);
			Object.assign(pop.style, { display: 'block', left: left + 'px', top: top + 'px' });
			text.value = '';
			text.focus();
		}

		// Alt+arrows: move the pick to the parent, first child or a sibling.
		function adjust(key) {
			const el = sel.el;
			const next = { ArrowUp: el.parentElement, ArrowDown: el.firstElementChild,
				ArrowLeft: el.previousElementSibling, ArrowRight: el.nextElementSibling }[key];
			if (!next || next === document.documentElement || own(next)) return;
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
			hovered = elementAt(e.clientX, e.clientY);
			show(hover, rectOf(hovered));
		});
		layer.addEventListener('pointerup', (e) => {
			if (!start || sel) return;
			const r = { x: Math.min(start.x, e.clientX), y: Math.min(start.y, e.clientY), width: Math.abs(e.clientX - start.x), height: Math.abs(e.clientY - start.y) };
			start = null;
			box.style.display = 'none';
			if (r.width >= 6 || r.height >= 6) { openPrompt(elementFor(r), r, 'area'); return; }
			if (e.ctrlKey || e.metaKey) {
				// Ctrl+click: step through the elements stacked under the cursor.
				if (!cycle || Math.hypot(e.clientX - cycle.x, e.clientY - cycle.y) > 4) cycle = { x: e.clientX, y: e.clientY, stack: stackAt(e.clientX, e.clientY), i: 0 };
				else cycle.i = (cycle.i + 1) % cycle.stack.length;
				hovered = cycle.stack[cycle.i];
				show(hover, rectOf(hovered));
				badge.textContent = `Layer ${cycle.i + 1}/${cycle.stack.length} · ${label(hovered)} · click to pick`;
				Object.assign(badge.style, { display: 'block', left: e.clientX + 12 + 'px', top: e.clientY + 12 + 'px' });
				return;
			}
			const el = cycle ? cycle.stack[cycle.i] : elementAt(e.clientX, e.clientY);
			openPrompt(el, rectOf(el), 'element');
		});

		function cancel() {
			sel = null;
			box.style.display = pop.style.display = hover.style.display = 'none';
		}

		function send() {
			const prompt = text.value.trim();
			if (!prompt || !sel) return;
			const { rect, mode, el } = sel;
			const ref = 'r' + Date.now();
			const payload = {
				ref, prompt, mode, rect,
				url: location.href, title: document.title,
				scroll_x: scrollX, scroll_y: scrollY,
				viewport_width: innerWidth, viewport_height: innerHeight, device_pixel_ratio: devicePixelRatio,
				selector: selectorFor(el),
				html: el.outerHTML.slice(0, 3000),
				text: (el.innerText || '').trim().slice(0, 500),
				source: sourceFor(el),
				styles: stylesFor(el),
			};
			cancel();
			// Hide the whole overlay so the screenshot shows the page as the user saw it.
			ui.style.display = pinsHost.style.display = 'none';
			requestAnimationFrame(() => requestAnimationFrame(() => {
				window.__annotate(JSON.stringify(payload));
				setTimeout(() => { ui.style.display = pinsHost.style.display = ''; }, 4000); // in case no ack comes
			}));
		}

		// Pins come from the server (data-annotate-pins), so they survive reloads
		// and show the status Claude set: blue open, amber in progress, green done.
		function renderPins() {
			let list = [];
			try { list = JSON.parse(document.documentElement.getAttribute('data-annotate-pins') || '[]'); } catch { /* keep empty */ }
			pinCount = list.length;
			updateTrash();
			pins.innerHTML = pinStyle;
			for (const p of list) {
				let r = { x: p.x, y: p.y, width: p.width, height: p.height };
				if (p.mode === 'element') {
					try {
						const el = document.querySelector(p.selector);
						if (el) { const b = el.getBoundingClientRect(); r = { x: b.left + scrollX, y: b.top + scrollY, width: b.width, height: b.height }; }
					} catch { /* invalid selector: keep the stored position */ }
				}
				const outline = document.createElement('div');
				outline.className = `outline ${p.status}`;
				Object.assign(outline.style, { left: r.x + 'px', top: r.y + 'px', width: r.width + 'px', height: r.height + 'px' });
				const pin = document.createElement('div');
				pin.className = `pin ${p.status}`;
				pin.textContent = String(p.n);
				pin.title = `${p.status}: ${p.prompt}`;
				Object.assign(pin.style, { left: r.x + 'px', top: r.y + 'px' });
				pins.append(outline, pin);
			}
		}

		new MutationObserver((records) => {
			for (const rec of records) {
				if (rec.attributeName === 'data-annotate-pins') renderPins();
				// Claude's screenshots: keep pins and buttons out of the picture.
				if (rec.attributeName === 'data-annotate-hidden') {
					ui.style.visibility = pinsHost.style.visibility = document.documentElement.hasAttribute('data-annotate-hidden') ? 'hidden' : '';
				}
				// Claude points at an element ("this one?").
				if (rec.attributeName === 'data-annotate-highlight' && document.documentElement.hasAttribute('data-annotate-highlight')) {
					let h = null;
					try { h = JSON.parse(document.documentElement.getAttribute('data-annotate-highlight')); } catch { /* ignore */ }
					const el = h && document.querySelector(h.selector);
					const flash = $('.flash');
					if (el) {
						show(flash, rectOf(el));
						flash.firstElementChild.textContent = h.message || 'Claude means this';
						clearTimeout(flash.timer);
						flash.timer = setTimeout(() => { flash.style.display = 'none'; }, 6000);
					}
				}
				if (rec.attributeName === 'data-annotate-ack' && document.documentElement.hasAttribute('data-annotate-ack')) {
					document.documentElement.removeAttribute('data-annotate-ack');
					ui.style.display = pinsHost.style.display = '';
				}
			}
		}).observe(document.documentElement, { attributes: true, attributeFilter: ['data-annotate-pins', 'data-annotate-ack', 'data-annotate-hidden', 'data-annotate-highlight'] });

		let resizeTimer;
		addEventListener('resize', () => { clearTimeout(resizeTimer); resizeTimer = setTimeout(renderPins, 150); });

		// Trash: deletes every annotation on this page. Two clicks, so a stray one does nothing.
		const plural = (n) => `${n} annotation${n === 1 ? '' : 's'}`;
		function updateTrash() {
			trash.disabled = pinCount === 0;
			if (!armed) tip.textContent = pinCount ? `Delete all ${plural(pinCount)} on this page` : 'No annotations on this page';
		}
		function disarm() {
			clearTimeout(armed);
			armed = null;
			trash.classList.remove('armed');
			tip.classList.remove('show');
			updateTrash();
		}
		trash.addEventListener('click', () => {
			if (!pinCount) return;
			if (!armed) {
				trash.classList.add('armed');
				tip.classList.add('show');
				tip.textContent = `Click again to delete ${plural(pinCount)}`;
				armed = setTimeout(disarm, 4000);
				return;
			}
			disarm();
			window.__annotate(JSON.stringify({ type: 'clear', url: location.href }));
		});

		fab.addEventListener('click', () => setActive(!active));
		$('.cancel').addEventListener('click', cancel);
		$('.send').addEventListener('click', send);
		text.addEventListener('keydown', (e) => {
			if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) send();
			else if (e.key === 'Escape') cancel();
			else if (e.altKey && e.key.startsWith('Arrow')) { e.preventDefault(); adjust(e.key); }
		});
		addEventListener('keydown', (e) => {
			if (e.altKey && (e.key === 'a' || e.key === 'A')) { e.preventDefault(); setActive(!active); }
			if (e.key === 'Escape' && active && !sel) setActive(false);
		}, true);

		renderPins();
	}

	if (document.documentElement && document.body) boot();
	else addEventListener('DOMContentLoaded', boot, { once: true });
})();
