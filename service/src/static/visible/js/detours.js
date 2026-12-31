// How much longer the trip gets by stopping at each station. The server works
// it out by road, a few stations at a time; until then (or if it can't), it's
// estimated from how far the station is from the route.

import { getDetours } from "./api.js";
import { t } from "./i18n.js";

// Leaving the route to reach a station and coming back is estimated as twice
// its straight-line distance from the route.
const DETOUR_FACTOR = 2;

// The most stations the server takes per request.
const MAX_STATIONS = 33;

// How many times to work out the plans again with the detours just loaded.
const MAX_ROUNDS = 6;

export class Detours {
	#known = new Map(); // station id -> { distance, duration }
	#asked = new Set();

	constructor(hash, routeIdx) {
		this.hash = hash;
		this.routeIdx = routeIdx;
	}

	// { distance (m), duration (s, null if it's an estimate) }
	of(station) {
		return (
			this.#known.get(station.id) ?? {
				distance: DETOUR_FACTOR * (station.distance_from_route ?? 0),
				duration: null,
			}
		);
	}

	// Whether the server hasn't been asked about it yet.
	isPending(station) {
		return !this.#asked.has(station.id);
	}

	// Loads the first few of `stations` that are pending.
	async load(stations) {
		const ids = [...new Set(stations.filter((s) => this.isPending(s)).map((s) => s.id))].slice(0, MAX_STATIONS);
		if (!ids.length) return;
		for (const { station, distance, duration } of await getDetours(this.hash, this.routeIdx, ids)) {
			this.#known.set(station, { distance, duration });
		}
		for (const id of ids) this.#asked.add(id);
	}

	/**
	 * Loads the detours the best plans depend on. A real detour can make
	 * another station the better one, whose detour is then needed too, so it
	 * repeats until every stop of the best plans has been asked about.
	 *
	 * @param {(k: number) => object[]} plan  the k best plans with the detours known so far
	 * @param {number} shown  how many plans have to be right
	 * @param {() => boolean} cancelled
	 */
	async refine(plan, shown, cancelled) {
		for (let round = 0; round < MAX_ROUNDS && !cancelled(); round++) {
			// The runners-up go along, as the likely replacements.
			const plans = plan(2 * shown);
			const stops = (list) => list.flatMap((p) => p.stops.map((s) => s.station));
			if (!stops(plans.slice(0, shown)).some((s) => this.isPending(s))) return;
			await this.load(stops(plans));
		}
	}
}

// "" when there's practically none.
export function detourText({ distance, duration }) {
	const km = (distance / 1000).toFixed(1);
	if (duration == null) return distance >= 100 ? t("~{km} km detour", { km }) : "";
	const min = Math.round(duration / 60);
	return distance >= 100 || min >= 1 ? t("{km} km, {min} min detour", { km, min }) : "";
}
