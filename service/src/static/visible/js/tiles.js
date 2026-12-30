// The map's background: OpenStreetMap's tiles, which only come in light. In
// the dark theme each one is recoloured as it loads. A CSS filter can't do it
// well: inverting turns the land brown and the streets darker than the blocks
// around them, when a dark map needs them lighter.

const clamp = (v) => Math.min(1, Math.max(0, v));
const mix = (a, b, k) => a + (b - a) * k;

// Linear interpolation over [x, y] points, in order of x.
function curve(points, x) {
	if (x <= points[0][0]) return points[0][1];
	for (let i = 1; i < points.length; i++) {
		const [x1, y1] = points[i];
		if (x > x1) continue;
		const [x0, y0] = points[i - 1];
		return mix(y0, y1, (x - x0) / (x1 - x0));
	}
	return points.at(-1)[1];
}

// Lightness in the tile -> lightness in the dark map. Text goes from dark to
// light and fills from light to dark, but white (the streets) ends up lighter
// than the land (0.94) and the buildings (0.82).
const NEUTRAL = [[0, 0.95], [0.3, 0.87], [0.5, 0.78], [0.62, 0.66], [0.7, 0.48], [0.78, 0.26], [0.82, 0.23], [0.9, 0.185], [0.94, 0.165], [0.965, 0.25], [1, 0.36]];
// Main roads: light enough to stand out, dark enough for their names to be read.
const ROADS = [[0.35, 0.6], [0.55, 0.54], [0.64, 0.45], [0.75, 0.42], [0.87, 0.35], [0.97, 0.3]];

// A tile's colour in the dark map; channels from 0 to 1.
export function darkColor(r, g, b) {
	const y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
	const saturation = Math.max(r, g, b) - Math.min(r, g, b);
	// How much the colour is each kind of thing, from 0 to 1.
	const fill = clamp((y - 0.55) / 0.12); // rather than text and icons
	const strong = clamp((saturation - 0.13) / 0.1); // the ground's colours are pale
	const road = r >= g - 0.02 && r > b ? Math.max(fill * strong, clamp((saturation - 0.35) / 0.1) * clamp((y - 0.33) / 0.05)) : 0;
	const water = g > r ? fill * clamp((b - r - 0.06) / 0.08) : 0;
	const green = fill * (1 - road) * clamp((g - Math.max(r, b) - 0.02) / 0.05);
	const ground = fill * (1 - Math.max(road, water, green));

	let light = curve(NEUTRAL, y);
	light = mix(light, curve(ROADS, y), road);
	light = mix(light, 0.17, water);
	light = mix(light, 0.205, green);

	let keep = mix(0.95, 0.3 + 0.45 * strong, fill); // of the colour
	keep = mix(keep, 0.55, green);
	keep = mix(keep, 0.75, water);
	keep = mix(keep, 0.8, road);

	// Motorways are pink: closer to amber, they're easier on the eyes.
	const pink = 0.7 * road * clamp((b - g + 0.12) / 0.12);
	// The ground is slightly blue, like the rest of the dark theme.
	return [
		clamp(light + keep * mix(r - y, 0.2, pink) - 0.035 * ground - 0.03 * green - 0.01 * water),
		clamp(light + keep * mix(g - y, -0.02, pink) - 0.002 * ground - 0.01 * water),
		clamp(light + keep * mix(b - y, -0.2, pink) + 0.055 * ground + 0.03 * green + 0.06 * water),
	];
}

// Tiles have few different colours, and share them.
const cache = new Map();

export function darken(pixels) {
	for (let i = 0; i < pixels.length; i += 4) {
		const key = (pixels[i] << 16) | (pixels[i + 1] << 8) | pixels[i + 2];
		let dark = cache.get(key);
		if (dark === undefined) {
			const [r, g, b] = darkColor(pixels[i] / 255, pixels[i + 1] / 255, pixels[i + 2] / 255);
			dark = (Math.round(r * 255) << 16) | (Math.round(g * 255) << 8) | Math.round(b * 255);
			cache.set(key, dark);
		}
		pixels[i] = dark >> 16;
		pixels[i + 1] = (dark >> 8) & 255;
		pixels[i + 2] = dark & 255;
	}
}

const isDark = () => document.documentElement.dataset.theme === "dark";

export function addTiles(map) {
	const Tiles = L.TileLayer.extend({
		createTile(coords, done) {
			if (!isDark()) return L.TileLayer.prototype.createTile.call(this, coords, done);
			const tile = document.createElement("canvas");
			const image = new Image();
			// Without it, the canvas wouldn't let its pixels be read.
			image.crossOrigin = "anonymous";
			image.onload = () => {
				tile.width = image.naturalWidth;
				tile.height = image.naturalHeight;
				const context = tile.getContext("2d", { willReadFrequently: true });
				context.drawImage(image, 0, 0);
				const data = context.getImageData(0, 0, tile.width, tile.height);
				darken(data.data);
				context.putImageData(data, 0, 0);
				// As an <img>'s: Leaflet drops the tiles without it when zooming.
				tile.complete = true;
				done(null, tile);
			};
			image.onerror = () => done(new Error("Couldn't load the tile"), tile);
			image.src = this.getTileUrl(coords);
			return tile;
		},
	});
	const layer = new Tiles("https://tile.openstreetmap.org/{z}/{x}/{y}.png", {
		maxZoom: 19,
		attribution: '&copy; <a href="http://www.openstreetmap.org/copyright">OpenStreetMap</a>',
	}).addTo(map);
	document.addEventListener("themechange", () => layer.redraw());
}
