// Picks the theme before the page draws: the one chosen in Settings on this
// device (kept in localStorage), else the system's. Loaded as a classic script
// in <head>, like lang.js, so a dark page never flashes white. css/theme.css
// has the colours; "themechange" on document tells the charts to redraw
// (theme_charts.js).
(() => {
	const KEY = "theme";
	const root = document.documentElement;
	const system = matchMedia("(prefers-color-scheme: dark)");

	// "light" | "dark" | null for the system's.
	function chosen() {
		try {
			const theme = localStorage.getItem(KEY);
			return theme === "light" || theme === "dark" ? theme : null;
		} catch {
			return null; // Storage blocked: follow the system.
		}
	}

	function apply(theme = chosen()) {
		const next = theme ?? (system.matches ? "dark" : "light");
		if (root.dataset.theme === next) return;
		root.dataset.theme = next;
		document.dispatchEvent(new Event("themechange"));
	}

	apply();
	system.addEventListener("change", () => apply());
	// Chosen in another tab, or before coming back to this page.
	addEventListener("storage", () => apply());
	addEventListener("pageshow", () => apply());

	// For the Settings page. `choose` returns whether it could be saved.
	window.theme = {
		chosen,
		choose(theme) {
			try {
				if (theme) localStorage.setItem(KEY, theme);
				else localStorage.removeItem(KEY);
			} catch {
				return false;
			}
			apply();
			return true;
		},
	};
})();
