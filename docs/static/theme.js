// Light, dark or system theme. The choice lives in the r3v3rs3_docs_theme cookie; with no choice the
// stylesheet follows prefers-color-scheme. The script loads in the head without defer, so a saved
// theme applies before the first paint.
(function (root) {
    "use strict";

    const COOKIE = "r3v3rs3_docs_theme";
    const THEMES = ["light", "dark"];
    const ONE_YEAR = 60 * 60 * 24 * 365;

    // The saved theme from a document.cookie string, or null. Any other value is ignored.
    function read(cookies) {
        for (const part of String(cookies || "").split(";")) {
            const at = part.indexOf("=");
            if (at === -1 || part.slice(0, at).trim() !== COOKIE) continue;
            const value = part.slice(at + 1).trim();
            return THEMES.includes(value) ? value : null;
        }
        return null;
    }

    // The cookie that saves a choice; "system" removes the saved theme.
    function cookieFor(choice, secure) {
        const theme = THEMES.includes(choice) ? choice : "";
        const age = theme ? ONE_YEAR : 0;
        return COOKIE + "=" + theme + "; Path=/; Max-Age=" + age + "; SameSite=Lax" + (secure ? "; Secure" : "");
    }

    root.R3Theme = { read: read, cookieFor: cookieFor, COOKIE: COOKIE };
})(typeof window !== "undefined" ? window : globalThis);

(function () {
    "use strict";
    if (typeof document === "undefined") return;
    const html = document.documentElement;

    function apply(theme) {
        if (theme) html.dataset.theme = theme;
        else delete html.dataset.theme;
    }

    function mark(choice) {
        for (const button of document.querySelectorAll(".theme-switch button")) {
            button.setAttribute("aria-pressed", String(button.dataset.choice === choice));
        }
    }

    apply(window.R3Theme.read(document.cookie));

    document.addEventListener("DOMContentLoaded", function () {
        mark(window.R3Theme.read(document.cookie) || "system");
        for (const button of document.querySelectorAll(".theme-switch button")) {
            button.addEventListener("click", function () {
                const choice = button.dataset.choice;
                document.cookie = window.R3Theme.cookieFor(choice, window.location.protocol === "https:");
                apply(window.R3Theme.read(document.cookie));
                mark(choice);
            });
        }
    });
})();
