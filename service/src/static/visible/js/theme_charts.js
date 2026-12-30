// Chart.js in the page's theme. Canvases can't use CSS variables, so datasets
// name theirs in `tint` (e.g. "--g95") and get its colour on every update, and
// a change of theme updates the charts. Import it before making any chart;
// on pages without Chart.js (Settings shares modules with the charts) it does
// nothing.

export const themeColor = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

if (globalThis.Chart) {
	Chart.register({
		id: "theme",
		beforeUpdate(chart) {
			for (const dataset of chart.data.datasets) {
				if (!dataset.tint) continue;
				const color = themeColor(dataset.tint);
				dataset.borderColor = color;
				// `tintAlpha`: two hex digits, for see-through fills.
				dataset.backgroundColor = color + (dataset.tintAlpha ?? "");
			}
		},
	});

	// Functions, as each chart keeps its own copy of the axes' options: these
	// are called again on every update.
	const muted = () => themeColor("--muted");
	const line = () => themeColor("--line");
	Chart.defaults.set("scale", { ticks: { color: muted }, grid: { color: line }, border: { color: line } });
	Chart.defaults.set("plugins.legend.labels", { color: muted });

	document.addEventListener("themechange", () => {
		for (const chart of Object.values(Chart.instances)) chart.update("none");
	});
}
