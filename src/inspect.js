// Evaluated in the page (main world) by the inspect and screenshot tools:
// everything Claude needs to know about one element.
(selector) => {
	const el = document.querySelector(selector);
	if (!el) return null;
	const b = el.getBoundingClientRect();
	const chain = [];
	for (let e = el; e && e !== document.documentElement; e = e.parentElement) {
		const hint = {};
		for (const a of e.attributes) if (a.name.startsWith('data-annotate-')) hint[a.name.slice(14)] = a.value;
		if (Object.keys(hint).length) chain.push(hint);
	}
	let page = null;
	try { page = JSON.parse(document.getElementById('annotate-context')?.textContent || 'null'); } catch { /* none */ }
	const cs = getComputedStyle(el);
	const props = ['display', 'position', 'width', 'height', 'margin', 'padding', 'font-family', 'font-size',
		'font-weight', 'line-height', 'color', 'background-color', 'border', 'border-radius', 'gap', 'text-align'];
	return {
		matches: document.querySelectorAll(selector).length,
		rect: { x: b.left + scrollX, y: b.top + scrollY, width: b.width, height: b.height },
		// toWellFormed: half an emoji at the cut would make the reply unparsable.
		html: el.outerHTML.slice(0, 3000).toWellFormed(),
		text: (el.innerText || '').trim().slice(0, 500).toWellFormed(),
		styles: Object.fromEntries(props.map((p) => [p, cs.getPropertyValue(p)])),
		source: { chain, page },
	};
}
