// Co-pilot: the route page for whoever is in the passenger seat. It follows
// the car along the route and says where to stop next, with no map to search.

import { advise, RouteProgress } from "./copilot_advice.js";
import { detourText } from "./detours.js";
import { LOCALE, t } from "./i18n.js";
import { formatDuration } from "./route.js";
import { escapeHtml } from "./stations.js";

const WHEN = [
	["now", t("Now")],
	["30", t("Within 30 min")],
	["60", t("Within 1 hour")],
	["best", t("Best price")],
];

const APPS = {
	waze: { name: "Waze", icon: "/files/images/waze.svg", url: (w) => `https://waze.com/ul?${new URLSearchParams({ ll: w, navigate: "yes" })}` },
	google: { name: "Google Maps", icon: "/files/images/google_maps.svg", url: (w) => `https://www.google.com/maps/dir/?${new URLSearchParams({ api: "1", destination: w })}` },
	apple: { name: "Apple Maps", icon: "/files/images/apple_maps.png", url: (w) => `https://maps.apple.com/?${new URLSearchParams({ daddr: w })}` },
};

// What can be done with a stop: the app that opens it, and the one that the
// links sent to the driver open in.
const DEFAULT_SHARING = { open: "waze", link: "waze" };

// Positions less precise than this say little about where on the route it is.
const MAX_ACCURACY_M = 2000;
const OFF_ROUTE_M = 3000;
const ARRIVED_M = 1000;
// This far past the chosen stop, it's behind.
const PASSED_M = 1000;
// Being this close to the stop counts as having been there.
const AT_STATION_M = 250;
// How long a drive's fuel is remembered for, if the page is closed.
const MEMORY_MS = 24 * 3600 * 1000;
const DETOURS_RETRY_MS = 60000;

const km = (m) => Math.round(m / 1000);
const time = (date) => date.toLocaleTimeString(LOCALE, { hour: "2-digit", minute: "2-digit", hour12: false });

/**
 * @param {L.Map} map
 * @param {object} opts
 * @param {object} opts.route  { geometry, legs } as returned by getRoute
 * @param {string} opts.id  identifies the route, to remember the drive's fuel
 * @param {import("./detours.js").Detours} opts.detours
 * @param {() => object[] | null} opts.getStations  the ones that can be used; null while they load
 * @param {() => object | null} opts.getCar
 * @param {(on: boolean) => any} [opts.onToggle]
 */
export function createCopilot(map, { route, id, detours, getStations, getCar, sharing = DEFAULT_SHARING, onToggle }) {
	const progress = new RouteProgress(route);
	const storageKey = `copilot:${id}`;

	let on = false;
	let position = progress.at(0);
	let gps = "waiting"; // "waiting" | "ok" | "blocked" | "manual"
	let watch = null;
	let following = true;

	// The tank: `litres` when the car was at `along`. What it has used since
	// follows from the distance. `placed` is false when the numbers came before
	// knowing where the car was: then they're for the first position found.
	// `chosen` is the stop sent to the driver, and `passed` the one to ask
	// about once it's behind. Both are kept with the rest: the page is opened
	// now and then, so it may not be open there.
	let tank = null;
	let when = "best";
	let picked = null;
	let advice = null;
	let near = null; // the stop the car has got to, until it leaves
	let panel = null; // "car" | "others" | null
	let loadingDetours = false;
	let retryDetoursAt = 0;

	const sheet = document.createElement("section");
	sheet.className = "copilot-sheet";
	sheet.setAttribute("aria-label", t("Co-pilot"));
	sheet.hidden = true;
	document.body.append(sheet);

	const recentre = document.createElement("button");
	recentre.type = "button";
	recentre.className = "copilot-recentre";
	recentre.textContent = t("Follow the car");
	recentre.hidden = true;
	recentre.addEventListener("click", () => {
		following = true;
		frame();
	});
	document.body.append(recentre);

	const toggle = L.control({ position: "topright" });
	toggle.onAdd = () => {
		const button = L.DomUtil.create("button", "map-button copilot-toggle");
		button.type = "button";
		L.DomEvent.disableClickPropagation(button);
		button.addEventListener("click", () => setOn(!on));
		return button;
	};
	toggle.addTo(map);

	// In a pane of their own: the other markers are hidden meanwhile.
	map.createPane("copilot").style.zIndex = 620;
	const car = L.marker([position.lat, position.lng], {
		pane: "copilot",
		interactive: false,
		keyboard: false,
		icon: L.divIcon({ className: "", html: '<div class="location-dot"></div>', iconSize: [20, 20] }),
	});
	const pin = L.marker([0, 0], { pane: "copilot", interactive: false, keyboard: false });

	// ---------- Fuel ----------

	function loadTank() {
		try {
			const saved = JSON.parse(localStorage.getItem(storageKey));
			if (saved && Date.now() - saved.at < MEMORY_MS && saved.litres >= 0 && saved.consumption > 0) return saved;
		} catch {
			// Unreadable or not allowed: ask again.
		}
		return null;
	}

	function setTank(litres, consumption) {
		tank = { ...tank, litres, consumption, along: position.along, placed: gps === "ok" || gps === "manual", at: Date.now() };
		saveTank();
	}

	function saveTank() {
		try {
			localStorage.setItem(storageKey, JSON.stringify(tank));
		} catch {
			// Private mode: it lasts until the page is closed.
		}
	}

	function remember(changes) {
		tank = { ...tank, ...changes };
		saveTank();
	}

	const litresNow = () => Math.max(0, tank.litres - ((position.along - tank.along) * tank.consumption) / 100000);
	const rangeKm = () => (litresNow() / tank.consumption) * 100;

	// ---------- Position ----------

	function moveTo(lat, lng) {
		position = progress.locate(lat, lng, gps === "ok" && watch != null ? position.along : null);
		if (!tank.placed) {
			remember({ along: position.along, placed: true });
		}
		car.setLatLng(position.offRoute > AT_STATION_M ? [lat, lng] : [position.lat, position.lng]);

		const { chosen } = tank;
		if (chosen && position.along > chosen.along + PASSED_M) {
			remember({ chosen: null, passed: chosen });
		}

		const at = (s) => map.distance([lat, lng], [s.latitud, s.longitud]) < AT_STATION_M;
		const stop = advice?.stop?.station;
		if (stop && at(stop)) near = stop;
		else if (near && !at(near)) {
			remember({ chosen: null, passed: { rotulo: near.rotulo } });
			near = null;
			picked = null;
		}
		refresh();
	}

	function startGps() {
		if (!navigator.geolocation) {
			gps = "blocked";
			return;
		}
		gps = "waiting";
		watch = navigator.geolocation.watchPosition(
			({ coords }) => {
				if (coords.accuracy > MAX_ACCURACY_M) return;
				const first = gps !== "ok";
				if (first) position = { ...position, along: null };
				gps = "ok";
				moveTo(coords.latitude, coords.longitude);
			},
			(e) => {
				// Tunnels and the like: keep the last position.
				if (e.code !== e.PERMISSION_DENIED) return;
				if (gps !== "manual") gps = "blocked";
				refresh();
			},
			{ enableHighAccuracy: true, maximumAge: 5000, timeout: 30000 },
		);
	}

	// Without GPS, tapping the map says where the car is.
	map.on("click", (e) => {
		if (!on || gps === "ok") return;
		gps = "manual";
		moveTo(e.latlng.lat, e.latlng.lng);
	});
	map.on("dragstart", () => {
		if (!on) return;
		following = false;
		recentre.hidden = false;
	});

	// ---------- Detours ----------

	// All of them, nearest first, while there's signal.
	async function loadDetours() {
		if (loadingDetours || Date.now() < retryDetoursAt) return;
		loadingDetours = true;
		try {
			while (on) {
				const pending = (getStations() ?? []).filter((s) => s.distance_along_route > position.along && detours.isPending(s));
				if (!pending.length) break;
				await detours.load(pending);
				refresh();
			}
		} catch (e) {
			console.error("No se pudieron calcular los desvíos", e);
			retryDetoursAt = Date.now() + DETOURS_RETRY_MS;
		} finally {
			loadingDetours = false;
		}
	}

	// ---------- The sheet ----------

	function refresh() {
		if (!on) return;
		const stations = getStations();
		const profile = getCar();
		if (!stations || !profile) {
			advice = null;
		} else {
			advice = advise(stations, {
				position,
				total: progress.total,
				car: { ...profile, consumption: tank.consumption },
				litres: litresNow(),
				now: new Date(),
				when,
				picked,
				shown: advice?.stop?.station.id ?? null,
				detourOf: (s) => detours.of(s),
			});
			loadDetours();
		}
		render();
		frame();
	}

	function statusLine() {
		if (gps === "waiting") return t("Looking for your position…");
		if (gps === "blocked") return t("Location is blocked. Allow it for this site, or tap the map where you are.");
		if (position.offRoute > OFF_ROUTE_M) return t("You're {km} km off the route.", { km: km(position.offRoute) });
		return "";
	}

	function note({ reason, compare }) {
		if (reason === "low") return { text: t("You're low on fuel: fill up here."), urgent: true };
		if (reason === "last") return { text: t("Don't go past this one: there's nothing else in time."), urgent: true };
		if (!compare) return { text: reason === "best" ? t("The best place to fill up on this trip.") : "" };
		const parts = [];
		if (!compare.bestStation) parts.push(t("You don't need fuel to get there: this is just for a break."));
		else if (compare.extra >= 0.5) {
			parts.push(
				t("About {cost} € more over the trip than waiting for {station}, in {town}.", {
					cost: compare.extra.toFixed(2),
					station: compare.bestStation.rotulo ?? "",
					town: compare.bestStation.municipio ?? "",
				}),
			);
		} else parts.push(t("Costs about the same as waiting."));
		if (compare.bestStation && compare.extraStops > 0) parts.push(t("You'd have to stop again later."));
		return { text: parts.join(" ") };
	}

	const where = (s) => `${s.latitud},${s.longitud}`;
	const link = (s) => APPS[sharing.link].url(where(s));

	function stopHtml(a) {
		const { stop } = a;
		const s = stop.station;
		const facts = [`${stop.price.toFixed(3)} €/L`, detourText(stop.detour)];
		if (stop.status === "closesSoon") facts.push(t("closes soon"));
		if (stop.status === "unknown") facts.push(t("unknown hours"));
		const { text, urgent } = note(a);
		const app = APPS[sharing.open];
		return `
			<div class="copilot-board">
				<div>
					<h2>${escapeHtml(s.rotulo ?? "")}</h2>
					<p>${escapeHtml(s.municipio ?? "")}</p>
					<p>${facts.filter(Boolean).join(" • ")}</p>
				</div>
				<div class="copilot-far">
					<b>${stop.distance < 10000 ? (stop.distance / 1000).toFixed(1) : km(stop.distance)} km</b>
					<p>${formatDuration(Math.max(0, s.duration))}</p>
					<p>${time(stop.eta)}</p>
				</div>
			</div>
			${text ? `<p class="copilot-note${urgent ? " urgent" : ""}">${escapeHtml(text)}</p>` : ""}
			<div class="copilot-actions">
				<a class="primary" href="${escapeHtml(app.url(where(s)))}" target="_blank" rel="noopener noreferrer"><img src="${app.icon}" alt="">${t("Open in {app}", { app: app.name })}</a>
				<button type="button" data-do="send">${t("Send to driver")}</button>
				<button type="button" data-do="copy">${t("Copy link")}</button>
			</div>
			${a.options.length > 1 ? `<button type="button" class="copilot-row" data-do="others"><span>${t("Not this one?")}</span><b>${t("Other stations")}</b></button>` : ""}`;
	}

	function emptyHtml(a) {
		const spare = km(rangeKm() * 1000 - (progress.total - position.along));
		const [title, text] = !a
			? [t("Loading stations…"), ""]
			: a.reason === "not_needed"
				? [t("No stop needed"), t("You'll arrive with about {km} km to spare. Choose a time above if you want a break.", { km: spare })]
				: a.reason === "no_car"
					? [t("The car isn't set up"), t("Its settings are on the normal map (consumption, tank and when to fill up).")]
					: when === "best"
						? [t("No station in range"), t("Nothing open that you can get to with the fuel you have.")]
						: [t("Nothing that soon"), t("There's no easy station in that time. Try a later one.")];
		return `<div class="copilot-board"><div><h2>${title}</h2><p>${text}</p></div></div>`;
	}

	function render() {
		// Typing in the car panel: leave it alone.
		if (panel === "car") return;
		if (panel === "others" && !(advice?.options.length > 1)) panel = null;
		const focused = sheet.contains(document.activeElement) ? document.activeElement.dataset : null;

		const left = progress.total - position.along;
		const status = statusLine();
		const summary = `<p class="copilot-status">${status || t("{km} km to go, about {time}", { km: km(left), time: formatDuration(progress.totalDuration - position.duration) })}</p>`;
		if (panel === "others") {
			sheet.innerHTML = `
				<h2 class="copilot-title">${t("Other stations")}</h2>
				<ul class="copilot-options">
					${advice.options
						.toSorted((a, b) => a.distance - b.distance)
						.map(
							(o) => `<li><button type="button" data-pick="${o.station.id}" aria-pressed="${o === advice.stop}">
								<span><b>${escapeHtml(o.station.rotulo ?? "")}</b><small>${escapeHtml([o.station.municipio, detourText(o.detour)].filter(Boolean).join(" • "))}</small></span>
								<span><b>${km(o.distance)} km</b><small>${o.price.toFixed(3)} €/L</small></span>
							</button></li>`,
						)
						.join("")}
				</ul>
				<button type="button" class="copilot-done" data-do="close">${t("Close")}</button>`;
		} else if (gps === "ok" && left < ARRIVED_M) {
			sheet.innerHTML = `<div class="copilot-board"><div><h2>${t("You've arrived")}</h2></div></div>`;
		} else {
			sheet.innerHTML = `
				${summary}
				${
					tank.passed
						? `<div class="copilot-ask"><span>${escapeHtml(t("Did you fill up at {station}?", { station: tank.passed.rotulo ?? "" }))}</span>
							<button type="button" data-do="filled">${t("Yes, full tank")}</button><button type="button" data-do="not-filled">${t("No")}</button></div>`
						: ""
				}
				<h2 class="copilot-title">${t("When do we stop?")}</h2>
				<div class="copilot-when">
					${WHEN.map(([key, text]) => `<button type="button" data-when="${key}" aria-pressed="${key === when}">${text}</button>`).join("")}
				</div>
				${advice?.stop ? stopHtml(advice) : emptyHtml(advice)}
				<button type="button" class="copilot-row" data-do="car"><span><b>${t("{km} km left", { km: Math.round(rangeKm()) })}</b> ${t("at {n} L/100 km", { n: tank.consumption.toFixed(1) })}</span><b>${t("Update")}</b></button>`;
		}
		// Redrawn with every position: whoever uses the keyboard stays put.
		if (focused) {
			const [key, value] = Object.entries(focused)[0] ?? [];
			if (key) sheet.querySelector(`[data-${key}="${value}"]`)?.focus({ preventScroll: true });
		}
	}

	// The two numbers as the car shows them. Changing only the consumption
	// changes the range too, since the tank holds the same.
	function openCar() {
		panel = "car";
		const litres = litresNow();
		let rangeTyped = false;
		sheet.innerHTML = `
			<form class="copilot-car">
				<h2 class="copilot-title">${t("What does the car say?")}</h2>
				${[
					["range", t("Range left (km)"), 10, Math.round(rangeKm()), "numeric"],
					["consumption", t("Consumption (L/100km)"), 0.1, tank.consumption.toFixed(1), "decimal"],
				]
					.map(
						([name, label, step, value, mode]) => `
						<label for="copilot-${name}">${label}</label>
						<div class="copilot-stepper">
							<button type="button" data-step="${-step}" data-for="${name}" aria-label="${t("Less")}">−</button>
							<input id="copilot-${name}" name="${name}" inputmode="${mode}" autocomplete="off" value="${value}">
							<button type="button" data-step="${step}" data-for="${name}" aria-label="${t("More")}">+</button>
						</div>`,
					)
					.join("")}
				<p class="copilot-note urgent" hidden>${t("Check the numbers: they don't look right.")}</p>
				<button class="copilot-done">${t("Done")}</button>
			</form>`;
		const form = sheet.querySelector("form");
		const { range, consumption } = form.elements;
		const read = (input) => Number(input.value.trim().replace(",", "."));
		const changed = (input) => {
			if (input === range) rangeTyped = true;
			else if (!rangeTyped && read(consumption) > 0) range.value = Math.round((litres / read(consumption)) * 100);
		};
		form.addEventListener("input", (e) => changed(e.target));
		form.addEventListener("click", (e) => {
			const button = e.target.closest("[data-step]");
			if (!button) return;
			const input = form.elements[button.dataset.for];
			const step = Number(button.dataset.step);
			const next = Math.max(0, (Math.round((read(input) || 0) / Math.abs(step)) + Math.sign(step)) * Math.abs(step));
			input.value = input === range ? next : next.toFixed(1);
			changed(input);
		});
		form.addEventListener("submit", (e) => {
			e.preventDefault();
			const [r, c] = [read(range), read(consumption)];
			if (!(r >= 0 && r <= 2500 && c >= 1 && c <= 40)) {
				form.querySelector(".copilot-note").hidden = false;
				return;
			}
			setTank((r * c) / 100, c);
			panel = null;
			refresh();
		});
		frame();
	}

	sheet.addEventListener("click", async (e) => {
		if (e.target.closest(".copilot-actions") && advice?.stop) {
			const { rotulo, distance_along_route } = advice.stop.station;
			remember({ chosen: { rotulo, along: position.along + distance_along_route } });
		}
		const button = e.target.closest("button");
		if (!button) return;
		const { when: newWhen, pick, do: action } = button.dataset;
		if (newWhen) {
			when = newWhen;
			picked = null;
			advice = null; // a new question: nothing to stick to
			refresh();
		} else if (pick) {
			picked = Number(pick);
			panel = null;
			refresh();
		} else if (action === "others" || action === "close") {
			panel = action === "others" ? "others" : null;
			refresh();
		} else if (action === "car") {
			openCar();
		} else if (action === "filled" || action === "not-filled") {
			remember({ passed: null });
			if (action === "filled") {
				setTank(getCar()?.tankSize ?? litresNow(), tank.consumption);
				when = "best";
			}
			refresh();
		} else if (action === "send" || action === "copy") {
			const stop = advice?.stop;
			if (stop) await share(button, stop, action);
		}
	});

	async function share(button, stop, action) {
		const url = link(stop.station);
		const text = t("Next stop: {station}, {town}, in {km} km", {
			station: stop.station.rotulo ?? "",
			town: stop.station.municipio ?? "",
			km: km(stop.distance),
		});
		try {
			if (action === "send" && navigator.share) {
				await navigator.share({ text, url });
				return;
			}
			// No share menu here (most computers): copy the whole message.
			await navigator.clipboard.writeText(action === "send" ? `${text}\n${url}` : url);
			button.textContent = t("Copied");
		} catch (e) {
			// Closing the share menu isn't an error.
			if (e.name !== "AbortError") button.textContent = t("Couldn't copy");
		}
	}

	// ---------- The map ----------

	// The car and where it's going next, in what the sheet leaves uncovered.
	function frame() {
		const stop = advice?.stop?.station;
		if (stop) {
			pin.setLatLng([stop.latitud, stop.longitud]);
			pin.setIcon(L.divIcon({ className: "", html: `<div class="copilot-pin">${advice.stop.price.toFixed(3)}</div>`, iconSize: [0, 0] }));
			pin.addTo(map);
		} else pin.remove();
		recentre.hidden = following;
		document.body.style.setProperty("--copilot-sheet", `${sheet.offsetHeight}px`);
		if (!following) return;

		const mapRect = map.getContainer().getBoundingClientRect();
		const sheetRect = sheet.getBoundingClientRect();
		const beside = sheetRect.width < mapRect.width * 0.7;
		const to = stop ? [stop.latitud, stop.longitud] : [progress.at(progress.total).lat, progress.at(progress.total).lng];
		map.fitBounds(L.latLngBounds([car.getLatLng(), to]), {
			paddingTopLeft: [40, 70],
			paddingBottomRight: [beside ? mapRect.right - sheetRect.left + 40 : 40, beside ? 40 : mapRect.bottom - sheetRect.top + 30],
			maxZoom: 15,
			animate: false,
		});
	}
	map.on("resize", () => on && frame());

	function labelToggle() {
		const button = toggle.getContainer();
		button.textContent = on ? t("Normal map") : t("Co-pilot");
	}

	function setOn(value) {
		if (value === on) return;
		on = value;
		document.body.classList.toggle("copilot", on);
		sheet.hidden = !on;
		labelToggle();
		if (on) {
			map.closePopup();
			following = true;
			car.addTo(map);
			const saved = tank ?? loadTank();
			const profile = getCar();
			if (saved) tank = saved;
			else tank = { litres: profile?.initialFuel ?? 0, consumption: profile?.consumption || 6, along: 0, placed: true, at: Date.now() };
			startGps();
			refresh();
			if (!saved) openCar();
		} else {
			if (watch != null) navigator.geolocation.clearWatch(watch);
			watch = null;
			panel = null;
			car.remove();
			pin.remove();
			recentre.hidden = true;
		}
		onToggle?.(on);
	}
	labelToggle();

	return { refresh, setOn };
}
