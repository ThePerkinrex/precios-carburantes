// The page of a stop sent to the driver: opens it in the app they choose.

import { getStationPlace } from "./api.js";
import { APPS } from "./copilot_setup.js";
import { t } from "./i18n.js";

const place = document.getElementById("place");

function appLink(href, text, icon) {
	const a = document.createElement("a");
	a.href = href;
	a.rel = "noopener noreferrer";
	if (icon) {
		const img = document.createElement("img");
		img.src = icon;
		img.alt = "";
		a.append(img);
	}
	a.append(text);
	return a;
}

try {
	const station = await getStationPlace(location.pathname.split("/").pop());
	const where = `${station.latitud},${station.longitud}`;
	document.getElementById("name").textContent = station.rotulo ?? "";
	place.textContent = [station.direccion, station.municipio].filter(Boolean).join(" · ");

	const links = Object.values(APPS).map((app) => appLink(app.url(where), t("Open in {app}", { app: app.name }), app.icon));
	// Android asks which of the installed apps to use; iPhones don't know these links.
	if (/Android/i.test(navigator.userAgent)) {
		links.push(appLink(`geo:${where}?q=${encodeURIComponent(`${where}(${station.rotulo ?? ""})`)}`, t("Another app")));
	}
	document.getElementById("apps").append(...links);
} catch (e) {
	place.textContent = e.status === 404 ? t("This station doesn't exist.") : t("Error: {error}", { error: e.message });
	place.className = "error";
}
