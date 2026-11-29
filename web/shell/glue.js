// What Picacho does in the page outside its canvas. Picacho (src/web/page.rs)
// calls the `picacho*` functions here; the site's host.js (window.picachoHost)
// says what the site provides. Loaded as a classic script before boot.js.
(() => {
	const DEFAULTS = {
		name: 'Picacho',
		brand: { name: 'Picacho', icon: 'brand/picacho.svg' },
		relay: null,
		account: null,
		topbarInset: 0,
		help: {},
		signOut: null
	};
	const host = (window.picachoHost = Object.assign({}, DEFAULTS, window.picachoHost));
	const wasm = () => window.picachoWasm;

	// ── Host settings Picacho reads at start-up ────────────────────────────
	window.picachoHostConfig = () => ({
		name: host.name ?? null,
		brand: host.brand ?? null,
		relay: host.relay ?? null,
		account: host.account ?? null,
		topbarInset: Number(host.topbarInset) || 0,
		signOut: host.signOut ?? null
	});
	window.picachoReady ??= () => {};
	/** Picacho panicked (its module traps next): kept for the loading screen. */
	window.picachoPanic = (message) => {
		window.picachoLastPanic = String(message);
		window.dispatchEvent(new CustomEvent('picacho-panic', { detail: window.picachoLastPanic }));
	};

	/**
	 * Room kept free at the topbar's trailing edge for something the site
	 * draws over the canvas there (an account menu, say), in CSS pixels.
	 */
	window.picachoSetTopbarInset = (px) => {
		host.topbarInset = Math.max(0, Math.round(px));
		wasm()?.picachoSetTopbarInset?.(host.topbarInset);
	};
	window.addEventListener('picacho-started', () => wasm()?.picachoSetTopbarInset?.(host.topbarInset));

	/** Picacho's appearance, so the page around it (and the site's own UI) can match. */
	window.picachoTheme = (dark, accent) => {
		const root = document.documentElement;
		root.dataset.theme = dark ? 'dark' : 'light';
		root.style.setProperty('--picacho-app-accent', `#${(accent >>> 0).toString(16).padStart(6, '0')}`);
		window.dispatchEvent(new CustomEvent('picacho-theme', { detail: { dark, accent } }));
	};
	window.picachoNavigate = (to) => {
		if (to) location.href = to;
	};

	// ── Pinch in Safari ────────────────────────────────────────────────────
	// Other browsers report a trackpad pinch as a wheel with Ctrl held, which
	// GPUI passes on (the reader's zoom); Safari sends gesture events instead.
	// Turn them into the same wheels (deltaY = -100·ln(scale step), as Chrome does).
	let lastScale = 1;
	const pinch = (event, start) => {
		event.preventDefault();
		if (start) lastScale = 1;
		const step = event.scale / lastScale;
		lastScale = event.scale;
		const target = document.elementFromPoint(event.clientX, event.clientY);
		if (!target || !(step > 0)) return;
		target.dispatchEvent(
			new WheelEvent('wheel', {
				bubbles: true,
				cancelable: true,
				clientX: event.clientX,
				clientY: event.clientY,
				ctrlKey: true,
				deltaY: -100 * Math.log(step)
			})
		);
	};
	window.addEventListener('gesturestart', (e) => pinch(e, true), { passive: false });
	window.addEventListener('gesturechange', (e) => pinch(e, false), { passive: false });
	window.addEventListener('gestureend', (e) => e.preventDefault(), { passive: false });

	// Notifications for new mail: asked for once, on the first click, since
	// browsers ask only in answer to one.
	if ('Notification' in window && Notification.permission === 'default') {
		window.addEventListener(
			'pointerdown',
			() => {
				Notification.requestPermission().catch(() => {});
			},
			{ once: true }
		);
	}
})();
