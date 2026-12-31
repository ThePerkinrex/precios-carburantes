import {
	addTripBlacklist,
	createTrip,
	createTripShare,
	getPricesOnRoute,
	getRoute,
	getTrip,
	getTrips,
	getUserState,
	removeTripBlacklist,
	routePageUrl,
	updateCar,
	updateFilter,
	updateTrip,
} from "./api.js";
import {
	ROUTE_COLORS,
	formatDistance,
	formatDuration,
	coordToLatLng,
	waypointDivIcon,
} from "./route.js";
import {
	buildDefaultPopupContent,
	createStationsLayer,
	getLogoKey,
	sortLogos,
	StationBlacklist,
} from "./stations.js";
import { addRouteOptionsControl } from "./route_options.js";
import { addMenuControl } from "./map_menu.js";
import { getLogos } from "./logos.js";
import { createTripAlternativesPanel } from "./trip_alternatives.js";
import { MyStations } from "./my_stations.js";
import { createCopilot } from "./copilot.js";
import { copilotSetupForm, DEFAULT_SETUP } from "./copilot_setup.js";
import { Detours, detourText } from "./detours.js";
import { arrivalTime, planStops, statusAt } from "./fuel_planner.js";
import { LOCALE, t } from "./i18n.js";
import { addTiles } from "./tiles.js";

// How many plans to offer.
const PLANS = 5;
// Settings change in bursts (typing, sliders): wait for them to settle before
// asking for detours.
const DETOURS_DELAY_MS = 400;

const icon = (path) =>
	`<svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${path}</svg>`;
const COPY_ICON = icon('<rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4V4h11v1"/>');
const COPIED_ICON = icon('<path d="M5 12l5 5 9-10"/>');

const STATUS_TEXT = {
	open: t("open"),
	closesSoon: t("closes soon"),
	closed: t("closed"),
	unknown: t("unknown hours"),
};

// The saved trip for this route, if any: the one in ?trip=, or else the
// user's most recently used trip on this same route.
async function findTrip(hash, routeIdx, tripId) {
	if (tripId) {
		try {
			return { trip: await getTrip(tripId) };
		} catch {
			return { trip: null, error: t("This trip doesn't exist or you don't have access to it.") };
		}
	}
	try {
		const { saved } = await getTrips();
		const mine = saved.find((s) => s.hash === hash && s.route_idx === routeIdx);
		return { trip: mine ? await getTrip(mine.id) : null };
	} catch {
		return { trip: null };
	}
}

function setTripInUrl(hash, routeIdx, tripId) {
	// The fragment says whether the co-pilot is on.
	history.replaceState(null, "", routePageUrl(hash, routeIdx, tripId) + location.hash);
}

async function load() {
	const url = new URL(location.href);
	const path = url.pathname.split("/");
	// /route/hash/id
	const hash = path[2];
	const route_idx = parseInt(path[3]);

	if (!hash || Number.isNaN(route_idx)) {
		location.assign("/files/map");
		return;
	}

	let route_data = getRoute(hash, route_idx);
	let logos = getLogos();
	let state = getUserState();
	let myStations = MyStations.load();
	let tripResult = findTrip(hash, route_idx, url.searchParams.get("trip"));

	// Zoom is added after the menu so the menu sits at the very top, as on the map.
	const map = L.map("map", { zoomControl: false }).setView([40.4165, -3.70256], 11);
	addMenuControl(map, state, null);
	L.control.zoom().addTo(map);

	addTiles(map);

	route_data = await route_data;

	const { waypoints, route } = route_data;

	// Route line, colored the same way route.js colors its alternatives
	// (keyed off this route's index so it's consistent across views).
	const color = ROUTE_COLORS[route_idx % ROUTE_COLORS.length];
	const latlngs = route.geometry.map(coordToLatLng);
	const routeLine = L.polyline(latlngs, {
		color,
		weight: 6,
		opacity: 0.95,
	}).addTo(map);

	// Waypoint markers, using the same route-waypoint-icon/marker classes
	// (and start/end modifiers) as the interactive route control.
	const last = waypoints.length - 1;
	waypoints.forEach((wp, i) => {
		const [lon, lat] = wp.location;
		L.marker([lat, lon], {
			icon: waypointDivIcon(i, i === 0, i === last && last > 0),
		})
			.addTo(map)
			.bindPopup(wp.name || t("Point {n}", { n: i + 1 }));
	});

	map.fitBounds(routeLine.getBounds(), { padding: [40, 40] });

	// Summary control, styled with the same route-summary/route-info
	// classes route.js uses for its panel summary.
	const info = L.control({ position: "topright" });
	info.onAdd = function () {
		const div = L.DomUtil.create("div", "route-summary");
		div.innerHTML = `
			<div class="route-info">
				<span class="route-distance">${formatDistance(route.distance)}</span>
				<span class="route-duration">${formatDuration(route.duration)}</span>
			</div>
		`;
		return div;
	};
	info.addTo(map);

	logos = await logos;
	const logos_sorted = sortLogos(logos);
	state = await state;
	myStations = await myStations;
	const { trip: loadedTrip, error: tripError } = await tripResult;
	if (tripError) setTripInUrl(hash, route_idx, null);
	else if (loadedTrip) setTripInUrl(hash, route_idx, loadedTrip.id);

	// { id, name, owned, owner } of the saved trip shown, or null. The
	// blacklist is saved with it only when it's the user's own.
	let trip = loadedTrip;

	// Someone else's trip is planned with their car, brands and stations, so
	// that both see the same plans. Changes to them last as long as the page.
	const owners = loadedTrip?.owner_settings ?? null;
	if (owners) {
		state = { ...state, car: owners.car, filter: owners.filter };
		myStations = MyStations.of(owners);
	}

	// Currently-rendered station layer, so we can tear it down and rebuild
	// it whenever the "distance from route" setting changes.
	let stationsLayer = null;
	// Bumped on every reload so a slow, superseded fetch can't clobber a
	// newer one (e.g. if the user drags the distance slider twice quickly).
	let requestToken = 0;

	const detours = new Detours(hash, route_idx);
	// Same, for the detours that the plans shown are waiting for.
	let plansToken = 0;

	let carSettings = null;
	let departure = new Date();
	let distance = null;
	let routeOptions = null;
	let price_data = null; // null until the first fetch lands

	let station_filter = state.filter;
	const blacklist = new StationBlacklist(loadedTrip?.blacklist ?? []);

	const copilot = createCopilot(map, {
		route,
		id: `${hash}:${route_idx}`,
		detours,
		getStations: usableStations,
		getCar: () => carSettings,
		getSetup: () => trip?.copilot ?? DEFAULT_SETUP,
		onToggle: (on) => {
			if (on) routeOptions?.close();
			history.replaceState(null, "", location.pathname + location.search + (on ? "#copilot" : ""));
		},
	});

	const alternativesPanel = createTripAlternativesPanel({
		onStationClick: focusStation,
		onPlanSelect: showPlan,
		// Phones: the open sheet would cover the car panel.
		onExpand: () => {
			if (isPhone()) routeOptions?.close();
		},
	});
	const tripControl = addTripControl();
	// The sheet isn't part of the map, but using it closes the map's dropdowns too.
	alternativesPanel.tripSlot
		.closest(".trip-alternatives-panel")
		.addEventListener("click", () => map.fire("mappanelopen", { id: "trip-options" }));

	// Phones: the bottom sheet covers half the map, so it gets out of the way
	// when something on the map (a station popup, the car panel) needs room.
	const isPhone = () => matchMedia("(max-width: 639px)").matches;

	// Phones: a station's popup needs the room the open sheet takes. The map
	// fires this before the popup pans into view (stations.js).
	map.on("popupopen", () => {
		if (isPhone()) alternativesPanel.minimize();
	});

	// The popup opens with the estimated detour, until the real one arrives.
	map.on("popupopen", async ({ popup }) => {
		const id = popup.getElement()?.querySelector(".route-detour")?.dataset.station;
		const station = id && price_data?.find((s) => String(s.id) === id);
		if (!station || !detours.isPending(station)) return;
		try {
			await detours.load([station]);
		} catch (e) {
			console.error("No se pudo calcular el desvío", e);
			return;
		}
		// Looked up again: the popup may have been redrawn, or closed.
		const el = document.querySelector(`.route-detour[data-station="${id}"]`);
		if (el) el.textContent = popupDetour(station);
	});

	blacklist.on("add", (stationId) => {
		if (trip?.owned) addTripBlacklist(trip.id, stationId).catch(tripControl.showError);
	});
	blacklist.on("delete", (stationId) => {
		if (trip?.owned) removeTripBlacklist(trip.id, stationId).catch(tripControl.showError);
	});
	blacklist.on("change", () => reloadStops());
	// Stations hidden everywhere are left out of the plans too.
	myStations.on(() => reloadStops());

	function focusStation(station) {
		const marker = stationsLayer?.markersById?.get(station.id);
		if (!marker) return;
		if (isPhone()) alternativesPanel.minimize();

		map.setView([station.latitud, station.longitud], 15);
		// Uncluster the marker before opening its popup.
		if (typeof stationsLayer.markers?.zoomToShowLayer === "function") {
			stationsLayer.markers.zoomToShowLayer(marker, () => marker.openPopup());
		} else {
			marker.openPopup();
		}
	}

	// Numbered rings over the selected plan's stops, above the clusters, on
	// the top-right corner of the station's price sign (stations.js: 32px
	// plus 16px per price row tall, 60px wide) so they don't hide its prices.
	// A stop gathered into a cluster gets its ring on the cluster's bubble
	// instead, with the numbers of all the stops inside it.
	const planLayer = L.layerGroup().addTo(map);
	let shownStops = [];
	function showPlan(plan) {
		shownStops = plan?.stops ?? [];
		placeStopBadges();
	}

	function placeStopBadges() {
		planLayer.clearLayers();
		const badges = new Map();
		shownStops.forEach((s, i) => {
			const marker = stationsLayer?.markersById?.get(s.station.id);
			// null when off screen: then it goes by the sign, as if unclustered.
			const shown = marker && stationsLayer.markers.getVisibleParent?.(marker);
			if (shown && shown !== marker) {
				const badge = badges.get(shown) ?? { latlng: shown.getLatLng(), stops: [], cluster: shown };
				badge.stops.push({ s, n: i + 1 });
				badges.set(shown, badge);
			} else {
				badges.set(s.station.id, { latlng: [s.station.latitud, s.station.longitud], stops: [{ s, n: i + 1 }] });
			}
		});

		for (const { latlng, stops, cluster } of badges.values()) {
			let dx, dy;
			if (cluster) {
				// On the bubble's top-right edge (it's centred on the point).
				const r = (cluster._icon?.offsetWidth || 40) / 2;
				dx = r - 2;
				dy = -(r - 2);
			} else {
				const st = stops[0].s.station;
				const rows = Math.max(1, (st.gasolina_95 != null) + (st.gasoleo_a != null));
				dx = 28;
				dy = -(32 + 16 * rows - 4);
			}
			const width = 44 + 14 * (stops.length - 1);
			L.marker(latlng, {
				icon: L.divIcon({
					className: "",
					html: `<div class="trip-stop-marker"><span>${stops.map((x) => x.n).join("·")}</span></div>`,
					iconSize: [width, 44],
					iconAnchor: [width / 2 - dx, 22 - dy],
				}),
				zIndexOffset: 1000,
				title: stops.map((x) => x.s.station.rotulo).join(", "),
			})
				.on("click", () => focusStation(stops[0].s.station))
				.addTo(planLayer);
		}
	}
	// Clusters split and merge as the map zooms, and appear as it pans.
	map.on("moveend", placeStopBadges);

	function popupDetour(eess) {
		const text = detourText(detours.of(eess));
		return text && `• ${text}`;
	}

	// The default popup, plus when we'd get there and whether it's open then.
	function buildPopupContent(eess, blacklist, context) {
		const eta = arrivalTime(eess, departure);
		const time = eta.toLocaleTimeString(LOCALE, { hour: "2-digit", minute: "2-digit", hour12: false });
		const status = statusAt(eess, eta);
		return `
			<div class="route-eta ${status}">
				${t("Arriving ~{time}", { time })}: <b>${STATUS_TEXT[status]}</b>
				• km ${(eess.distance_along_route / 1000).toFixed(1)}
				<span class="route-detour" data-station="${eess.id}">${popupDetour(eess)}</span>
			</div>
			${buildDefaultPopupContent(eess, blacklist, context)}`;
	}

	async function reloadStations(maxDistance) {
		const token = ++requestToken;
		const data = await getPricesOnRoute(hash, route_idx, {
			max_distance: maxDistance,
			order_by: "DistanceAlongRoute",
		});
		if (token !== requestToken) return; // a newer request already landed
		price_data = data;

		if (stationsLayer) {
			map.removeLayer(stationsLayer.markers);
			map.removeControl(stationsLayer.control);
		}

		// Everything about rendering the stations themselves (markers, popups,
		// clustering, and the brand layer control) lives in stations.js.
		stationsLayer = createStationsLayer(map, price_data, logos, {
			filter: state.filter,
			onFilterChange: (filter) => {
				station_filter = filter;
				if (!owners) updateFilter(filter);
				reloadStops();
			},
			blacklist,
			buildPopupContent,
			myStations,
		});
		stationsLayer.markers.on("animationend", placeStopBadges);
	}

	// The ones the plans can use; null while they load.
	function usableStations() {
		return (
			price_data?.filter(
				(s) =>
					// Saved stations show whatever the brand filter (stations.js).
					(station_filter.has(getLogoKey(s, logos, logos_sorted).logoKey) || myStations.isSaved(s.id)) &&
					!blacklist.has(s.id) &&
					!myStations.isHidden(s.id) &&
					Number.isFinite(s.distance_along_route),
			) ?? null
		);
	}

	async function reloadStops() {
		copilot.refresh();
		const token = ++plansToken;
		if (!carSettings) return;
		const stations = usableStations();
		if (!stations) {
			alternativesPanel.update({ plans: [], diagnosis: { reason: "loading" } }, departure);
			return;
		}

		const plan = (k) =>
			planStops(stations, {
				totalDistanceM: route.distance,
				car: carSettings,
				departure,
				detourOf: (station) => detours.of(station),
				k,
			});
		const cancelled = () => token !== plansToken;

		// The plans with what's known already, then with the real detours.
		alternativesPanel.update(plan(PLANS), departure);
		await new Promise((resolve) => setTimeout(resolve, DETOURS_DELAY_MS));
		try {
			await detours.refine((k) => plan(k).plans, PLANS, cancelled);
		} catch (e) {
			console.error("No se pudieron calcular los desvíos", e);
		}
		if (!cancelled()) alternativesPanel.update(plan(PLANS), departure);
	}

	// The car profile as the server stores it (initialFuel stays local).
	const toServerCar = (car) => ({
		fuel: car.fuel,
		consumption: car.consumption,
		tank_size: car.tankSize,
		stop_min: car.stopMin,
		stop_max: car.stopMax,
	});
	let savedCar = JSON.stringify(state.car);

	routeOptions = addRouteOptionsControl(map, {
		position: "topleft",
		initialDistance: trip?.max_distance ?? undefined,
		// Nor the distance, car and fuel this browser remembers.
		persist: !owners,
		carTitle: owners ? t("{user}'s car", { user: trip.owner }) : undefined,
		initialCar: {
			fuel: state.car.fuel,
			consumption: state.car.consumption,
			tankSize: state.car.tank_size,
			stopMin: state.car.stop_min,
			stopMax: state.car.stop_max,
		},
		onDistanceChange: async (newDistance) => {
			const initial = distance === null;
			distance = newDistance;
			if (!initial && trip?.owned) {
				updateTrip(trip.id, { max_distance: distance }).catch(tripControl.showError);
			}
			try {
				await reloadStations(distance);
			} catch (e) {
				console.error("No se pudieron cargar las gasolineras", e);
				alternativesPanel.update({ plans: [], diagnosis: { reason: "error" } }, departure);
				return;
			}
			reloadStops();
		},
		onCarChange: (car) => {
			carSettings = car;
			const serverCar = JSON.stringify(toServerCar(car));
			if (!owners && serverCar !== savedCar) {
				savedCar = serverCar;
				updateCar(toServerCar(car)).catch((e) => console.error("No se pudo guardar el coche", e));
			}
			reloadStops();
		},
		onDepartureChange: (date) => {
			departure = date;
			reloadStops();
		},
		onPanelToggle: (open) => {
			if (open && isPhone()) alternativesPanel.minimize();
		},
	});

	if (location.hash === "#copilot" || (owners && (trip.copilot ?? DEFAULT_SETUP).start)) copilot.setOn(true);

	// Box at the top of the plans sheet: which saved trip this is, and
	// saving / renaming / sharing it.
	function addTripControl() {
		const box = alternativesPanel.tripSlot;
		let message = tripError ?? "";
		let shareUrl = null;
		let setup = null; // kept while the box is redrawn, so it stays open
		if (trip?.owned) showSetup();

		function showSetup() {
			setup = copilotSetupForm(trip.id, trip.copilot, {
				onChange: (copilotSetup) => {
					trip.copilot = copilotSetup;
					copilot.refresh();
				},
				onError: showError,
			});
		}

		function defaultName() {
			const from = waypoints[0]?.name;
			const to = waypoints[last]?.name;
			return from && to ? `${from} → ${to}` : t("My trip");
		}

		async function save() {
			const name = prompt(t("Trip name"), trip?.name ?? defaultName())?.trim();
			if (!name) return;
			try {
				const { id } = await createTrip({
					hash,
					route_idx,
					name,
					max_distance: distance,
					blacklist: [...blacklist.blacklist],
				});
				if (owners) {
					// A copy is planned with the user's own car and stations.
					location.assign(routePageUrl(hash, route_idx, id));
					return;
				}
				trip = { id, name, owned: true, owner: state.display_name };
				showSetup();
				message = "";
				shareUrl = null;
				setTripInUrl(hash, route_idx, id);
				render();
			} catch (e) {
				showError(e);
			}
		}

		async function rename() {
			const name = prompt(t("Trip name"), trip.name)?.trim();
			if (!name || name === trip.name) return;
			try {
				await updateTrip(trip.id, { name });
				trip.name = name;
				render();
			} catch (e) {
				showError(e);
			}
		}

		async function share() {
			try {
				shareUrl = (await createTripShare(trip.id)).url;
				message = "";
				render();
				showLink();
				await navigator.clipboard?.writeText(shareUrl);
				message = t("Link copied.");
				render();
				showLink();
			} catch (e) {
				if (shareUrl) render(); // clipboard refused: the link is still shown
				else showError(e);
			}
		}

		// On a small screen the sheet may be scrolled away from it.
		function showLink() {
			box.querySelector(".trip-control-share")?.scrollIntoView({ block: "nearest" });
		}

		function button(text, onClick) {
			const b = document.createElement("button");
			b.type = "button";
			b.textContent = text;
			b.addEventListener("click", onClick);
			return b;
		}

		function render() {
			box.replaceChildren();

			const title = document.createElement("div");
			title.className = "trip-control-title";
			const actions = document.createElement("div");
			actions.className = "trip-control-actions";

			if (!trip) {
				title.textContent = t("Unsaved trip");
				actions.append(button(t("Save trip"), save));
			} else if (trip.owned) {
				title.textContent = trip.name;
				actions.append(button(t("Rename"), rename), button(t("Share"), share));
			} else {
				title.textContent = `${trip.name} · ${t("from {user}", { user: trip.owner })}`;
				const note = document.createElement("div");
				note.className = "trip-control-note";
				note.textContent =
					t("Planned with {user}'s car, brands and stations. Your changes aren't saved.", { user: trip.owner });
				box.append(title, note);
				actions.append(button(t("Save a copy"), save));
			}
			if (!box.contains(title)) box.append(title);
			box.append(actions);
			if (shareUrl) {
				const shareBox = document.createElement("div");
				shareBox.className = "trip-control-share";
				const input = document.createElement("input");
				input.readOnly = true;
				input.value = shareUrl;
				input.addEventListener("focus", () => input.select());
				const note = document.createElement("div");
				note.className = "trip-control-note";
				note.textContent =
					t("Works for one person only: the first to open it. It expires in 7 days if nobody uses it.");
				const close = button(t("Close"), () => {
					shareUrl = null;
					message = "";
					render();
				});
				close.className = "trip-control-share-close";
				const copy = button("", async () => {
					try {
						await navigator.clipboard.writeText(input.value);
						copy.innerHTML = COPIED_ICON;
						copy.title = t("Copied");
					} catch {
						// Refused: leave it selected, to copy by hand.
						input.select();
						copy.title = t("Couldn't copy");
					}
					copy.setAttribute("aria-label", copy.title);
				});
				copy.className = "trip-control-copy";
				copy.innerHTML = COPY_ICON;
				copy.title = t("Copy link");
				copy.setAttribute("aria-label", copy.title);
				const linkRow = document.createElement("div");
				linkRow.className = "trip-control-link";
				linkRow.append(input, copy);
				shareBox.append(linkRow, note, close);
				box.append(shareBox);
			}

			if (message) {
				const msg = document.createElement("div");
				msg.className = "trip-control-message";
				msg.textContent = message;
				box.append(msg);
			}

			// Last, so that a new link shows up right under the Share button.
			if (setup) box.append(setup);
		}

		function showError(e) {
			console.error(e);
			message = t("Error: {error}", { error: e.message });
			render();
		}

		render();

		return { showError };
	}
}

load();
