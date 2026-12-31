// What the co-pilot offers to do with a stop, which the owner of a trip
// chooses for whoever they share it with.

import { updateTrip } from "./api.js";
import { t } from "./i18n.js";

// Where a stop can be opened. `url` takes "<lat>,<lng>".
export const APPS = {
	waze: { name: "Waze", icon: "/files/images/waze.svg", url: (w) => `https://waze.com/ul?${new URLSearchParams({ ll: w, navigate: "yes" })}` },
	google: { name: "Google Maps", icon: "/files/images/google_maps.svg", url: (w) => `https://www.google.com/maps/dir/?${new URLSearchParams({ api: "1", destination: w })}` },
	apple: { name: "Apple Maps", icon: "/files/images/apple_maps.png", url: (w) => `https://maps.apple.com/?${new URLSearchParams({ daddr: w })}` },
};

// Until the owner changes it. As CopilotSetup in api/trips.rs.
export const DEFAULT_SETUP = { start: true, apps: ["waze"], send: true, copy: true, link: "any" };

// The link to a stop that's sent to the driver.
export function stopLink(station, app) {
	if (app === "any") return `${location.origin}/stop/${station.id}`;
	return APPS[app].url(`${station.latitud},${station.longitud}`);
}

/**
 * The settings of trip `id`, saved as they change.
 * @param {object | null} setup  the trip's `copilot`
 * @param {(setup: object) => any} [onChange]
 */
export function copilotSetupForm(id, setup, { onChange, onError }) {
	setup = setup ?? DEFAULT_SETUP;
	const check = (name, value, checked, text) =>
		`<label><input type="checkbox" name="${name}" value="${value}" ${checked ? "checked" : ""}><span>${text}</span></label>`;
	const links = { any: t("Any app: the driver chooses"), ...Object.fromEntries(Object.entries(APPS).map(([k, a]) => [k, a.name])) };

	const details = document.createElement("details");
	details.className = "copilot-setup";
	details.innerHTML = `
		<summary>${t("What your co-pilot gets")}</summary>
		<form>
			<p>${t("They see your car, brands and stations, as you have them at the time.")}</p>
			${check("start", "", setup.start, t("Open the trip in the co-pilot"))}
			<fieldset>
				<legend>${t("Buttons for a stop")}</legend>
				${Object.entries(APPS).map(([k, a]) => check("apps", k, setup.apps.includes(k), t("Open in {app}", { app: a.name }))).join("")}
				${check("send", "", setup.send, t("Send to driver"))}
				${check("copy", "", setup.copy, t("Copy link"))}
			</fieldset>
			<label class="copilot-setup-link"><span>${t("Links sent to the driver open in")}</span>
				<select name="link">${Object.entries(links).map(([k, text]) => `<option value="${k}" ${k === setup.link ? "selected" : ""}>${text}</option>`).join("")}</select>
			</label>
			<p role="status"></p>
		</form>`;
	const form = details.querySelector("form");
	const status = form.querySelector("[role=status]");
	form.addEventListener("submit", (e) => e.preventDefault());

	// One at a time, so that the last change is the one that stays.
	let saving = Promise.resolve();
	form.addEventListener("change", () => {
		const { start, apps, send, copy, link } = form.elements;
		const next = {
			start: start.checked,
			apps: [...apps].filter((a) => a.checked).map((a) => a.value),
			send: send.checked,
			copy: copy.checked,
			link: link.value,
		};
		status.textContent = "";
		saving = saving
			.then(() => updateTrip(id, { copilot: next }))
			.then(() => {
				status.textContent = t("Saved.");
				onChange?.(next);
			})
			.catch(onError);
	});
	return details;
}
