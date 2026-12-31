// What the co-pilot (copilot.js) needs to know, without any interface: where
// on the route a position is, and where to stop from there.

import { arrivalTime, planStops, priceFor, statusAt } from "./fuel_planner.js";

const EARTH_M_PER_DEG = 111320;

// A route's line with the distance and time from its start to each point.
export class RouteProgress {
	constructor(route) {
		this.points = route.geometry; // { x: lon, y: lat }
		this.distance = [0];
		this.duration = [0];
		for (const { annotation } of route.legs) {
			annotation.distance.forEach((d, i) => {
				this.distance.push(this.distance.at(-1) + d);
				this.duration.push(this.duration.at(-1) + annotation.duration[i]);
			});
		}
		this.total = this.distance.at(-1);
		this.totalDuration = this.duration.at(-1);
	}

	// The closest point of the route: { along (m), duration (s), offRoute (m), lat, lng }.
	// Where the route passes twice nearby, the one closest to `lastAlong`.
	locate(lat, lng, lastAlong = null) {
		const kx = EARTH_M_PER_DEG * Math.cos((lat * Math.PI) / 180);
		const ky = EARTH_M_PER_DEG;
		const last = Math.min(this.points.length, this.distance.length) - 1;
		const near = [];
		let closest = Infinity;
		for (let i = 0; i < last; i++) {
			const ax = (this.points[i].x - lng) * kx;
			const ay = (this.points[i].y - lat) * ky;
			const dx = (this.points[i + 1].x - this.points[i].x) * kx;
			const dy = (this.points[i + 1].y - this.points[i].y) * ky;
			const len2 = dx * dx + dy * dy;
			const f = len2 > 0 ? Math.min(1, Math.max(0, -(ax * dx + ay * dy) / len2)) : 0;
			const offRoute = Math.hypot(ax + f * dx, ay + f * dy);
			if (offRoute > closest + 50) continue;
			closest = Math.min(closest, offRoute);
			near.push({ i, f, offRoute });
		}
		const candidates = near.filter((c) => c.offRoute <= closest + 50).map((c) => ({ ...this.#point(c.i, c.f), offRoute: c.offRoute }));
		const cost = lastAlong == null ? (c) => c.offRoute : (c) => Math.abs(c.along - lastAlong);
		return candidates.reduce((a, b) => (cost(b) < cost(a) ? b : a));
	}

	at(along) {
		const next = this.distance.findIndex((d) => d > along);
		const i = next === -1 ? this.distance.length - 2 : Math.max(0, next - 1);
		const edge = this.distance[i + 1] - this.distance[i];
		return this.#point(i, edge > 0 ? Math.min(1, Math.max(0, (along - this.distance[i]) / edge)) : 0);
	}

	#point(i, f) {
		const mix = (a, b) => a + f * (b - a);
		return {
			along: mix(this.distance[i], this.distance[i + 1]),
			duration: mix(this.duration[i], this.duration[i + 1]),
			lat: mix(this.points[i].y, this.points[i + 1].y),
			lng: mix(this.points[i].x, this.points[i + 1].x),
		};
	}
}

// A station this close ahead can't be suggested any more: no time to react.
const TOO_CLOSE_M = 1500;
// ...but one already suggested stays until it's this far behind.
const PASSED_M = 500;
// Detours longer than this aren't an easy stop.
const EASY_DETOUR_S = 360;
// Seconds per meter, for detours whose time isn't known yet (40 km/h).
const DETOUR_S_PER_M = 0.09;
// Keep suggesting the same station unless another saves more than this (€).
const WORTH_CHANGING = 0.5;
const OTHERS = 4;

/**
 * Where to stop, from a point of the route on.
 *
 * @param {object[]} stations  as returned by getPricesOnRoute, already filtered
 * @param {object} opts
 * @param {{ along: number, duration: number }} opts.position
 * @param {number} opts.total  the route's length (m)
 * @param {object} opts.car  { fuel, consumption, tankSize, stopMin, stopMax }
 * @param {number} opts.litres  in the tank now
 * @param {Date} opts.now
 * @param {"now" | "30" | "60" | "best"} opts.when
 * @param {(station: object) => { distance: number, duration: number | null }} opts.detourOf
 * @param {number | null} [opts.picked]  the station chosen by hand
 * @param {number | null} [opts.shown]  the station suggested until now
 * @returns {{ stop: object | null, reason: string, options: object[], compare: object | null }}
 *   stop and options: { station, distance (m), eta, status, detour, price }
 *   reason: "best" | "sooner" | "picked", or, more pressing, "low" (under the minimum) |
 *     "last" (no other station before running low); without a stop, "not_needed" |
 *     "none" (nothing in reach that soon) | "no_car"
 *   compare: against the best plan, { extra (€), extraStops, bestStation (null if it has no stops) }
 */
export function advise(stations, { position, total, car, litres, now, when, detourOf, picked = null, shown = null }) {
	const none = (reason) => ({ stop: null, reason, options: [], compare: null });
	if (!(car.consumption > 0) || !(car.tankSize > 0)) return none("no_car");

	const perMeter = car.consumption / 100000;
	const left = total - position.along;
	// The stations ahead, as if the route started here.
	const ahead = stations
		.map((s) => ({
			...s,
			distance_along_route: s.distance_along_route - position.along,
			duration: s.duration - position.duration,
		}))
		.filter((s) => priceFor(s, car.fuel) != null && s.distance_along_route > (s.id === picked || s.id === shown ? -PASSED_M : TOO_CLOSE_M));

	const describe = (station) => {
		const detour = detourOf(station);
		const eta = arrivalTime(station, now);
		return {
			station,
			distance: Math.max(0, station.distance_along_route),
			eta,
			status: statusAt(station, eta),
			detour,
			detourTime: detour.duration ?? detour.distance * DETOUR_S_PER_M,
			price: priceFor(station, car.fuel),
		};
	};
	const options = ahead
		.map(describe)
		.filter((o) => o.status !== "closed" && (o.distance + o.detour.distance) * perMeter < litres)
		.sort((a, b) => a.distance - b.distance);
	const easy = options.filter((o) => o.detourTime < EASY_DETOUR_S);

	const plan = (from, fuel, stopMax, k = 1) =>
		planStops(
			ahead
				.filter((s) => s.distance_along_route > from.distance)
				.map((s) => ({ ...s, distance_along_route: s.distance_along_route - from.distance, duration: s.duration - from.duration })),
			{
				totalDistanceM: left - from.distance,
				car: { ...car, stopMax, initialFuel: fuel },
				departure: new Date(now.getTime() + from.duration * 1000),
				detourOf,
				k,
			},
		);
	const start = { distance: 0, duration: 0 };
	let { plans, diagnosis } = plan(start, litres, car.stopMax, 5);
	// Better to fill up earlier than the user likes than not to get there.
	if (!plans.length) ({ plans, diagnosis } = plan(start, litres, car.tankSize, 5));
	if (diagnosis?.reason === "bad_range") return none("no_car");

	const firstStop = (p) => p?.stops[0]?.station.id ?? null;
	const best =
		plans.find((p) => shown != null && firstStop(p) === shown && p.totalStops === plans[0].totalStops && p.totalCost < plans[0].totalCost + WORTH_CHANGING) ??
		plans[0];
	const bestId = firstStop(best);
	const bestOption = options.find((o) => o.station.id === bestId) ?? null;

	// What filling up there costs per litre, detour included.
	const litresAt = (o) => Math.max(1, car.tankSize - Math.max(0, litres - o.distance * perMeter));
	const perLitre = (o) => o.price * (1 + (o.detour.distance * perMeter) / litresAt(o));
	const cheapest = (list) => list.toSorted((a, b) => perLitre(a) - perLitre(b));
	const within = (seconds) => cheapest(easy.filter((o) => o.station.duration <= seconds));

	let list;
	let reason = when === "best" ? "best" : "sooner";
	if (!best) {
		// It can't get there without running low, wherever it stops.
		const low = litres <= car.stopMin;
		const safe = (easy.length ? easy : options).filter((o) => litres - o.distance * perMeter >= car.stopMin);
		reason = low || !safe.length ? "low" : "last";
		list = reason === "low" ? (easy.length ? easy : options) : safe.toReversed();
		if (when !== "best" && reason === "last") {
			reason = "sooner";
			list = when === "now" ? easy : within(when === "30" ? 1800 : 3600);
		}
	} else if (when === "best") {
		list = [...(bestOption ? [bestOption] : []), ...within(5400).filter((o) => o.station.id !== bestId)];
	} else {
		list = when === "now" ? easy : within(when === "30" ? 1800 : 3600);
	}

	const byHand = picked != null ? options.find((o) => o.station.id === picked) : null;
	let stop = byHand ?? null;
	if (!stop && when === "best" && best && !bestOption) {
		return { ...none("not_needed"), options: list.slice(0, OTHERS) };
	}
	if (!stop) {
		stop = (when === "now" && list.find((o) => o.station.id === shown)) || list[0] || null;
	} else if (reason === "best" || reason === "last") reason = "picked";
	if (!stop) return none("none");
	list = list.slice(0, OTHERS);
	if (!list.includes(stop)) list = [stop, ...list.slice(0, OTHERS - 1)];

	return { stop, reason, options: list, compare: compare() };

	// The whole trip stopping there, against the best plan.
	function compare() {
		if (!best || stop.station.id === bestId) return null;
		const rest = plan({ distance: stop.distance, duration: stop.station.duration }, car.tankSize, car.stopMax).plans[0];
		if (!rest) return null;
		const cost = litresAt(stop) * perLitre(stop) + rest.totalCost;
		return {
			extra: cost - best.totalCost,
			extraStops: 1 + rest.totalStops - best.totalStops,
			bestStation: bestOption?.station ?? null,
		};
	}
}
