// Site search over the page index that Zola writes for each language (search_index.<lang>.json,
// fuse_json format: url, title, description, body). The index is fetched the first time the search
// dialog opens.
(function (root) {
    "use strict";

    // A query longer than this is cut, so a pasted page of text cannot stall the browser.
    const MAX_QUERY = 200;
    const MAX_RESULTS = 12;

    // Lower case by the rules of the page language, so a Turkish "İzin" matches "izin".
    function normalize(text, locale) {
        return String(text || "").toLocaleLowerCase(locale);
    }

    function terms(query, locale) {
        return normalize(String(query || "").slice(0, MAX_QUERY), locale)
            .split(/\s+/)
            .filter(Boolean);
    }

    function count(haystack, needle) {
        let n = 0;
        for (let at = haystack.indexOf(needle); at !== -1 && n < 20; at = haystack.indexOf(needle, at + needle.length)) {
            n += 1;
        }
        return n;
    }

    // The text around the first match of the first term, split into before, match and after.
    function snippet(body, needle, locale) {
        const flat = String(body || "").replace(/\s+/g, " ").trim();
        const lower = normalize(flat, locale);
        // Lower casing can change the length of a string; then only the lower case text lines up.
        const text = lower.length === flat.length ? flat : lower;
        const at = lower.indexOf(needle);
        if (at === -1) return { before: text.slice(0, 160), match: "", after: "" };
        const start = Math.max(0, at - 60);
        const end = Math.min(text.length, at + needle.length + 100);
        return {
            before: (start > 0 ? "…" : "") + text.slice(start, at),
            match: text.slice(at, at + needle.length),
            after: text.slice(at + needle.length, end) + (end < text.length ? "…" : ""),
        };
    }

    // Pages that contain every term, best first: a term in the title weighs most, then the
    // description, then each occurrence in the body.
    function search(entries, query, locale) {
        const words = terms(query, locale);
        if (words.length === 0) return [];
        const hits = [];
        for (const entry of entries) {
            const title = normalize(entry.title, locale);
            const description = normalize(entry.description, locale);
            const body = normalize(entry.body, locale);
            let score = 0;
            let all = true;
            for (const word of words) {
                const inBody = count(body, word);
                const inTitle = title.includes(word);
                const inDescription = description.includes(word);
                if (!inBody && !inTitle && !inDescription) { all = false; break; }
                score += (inTitle ? 100 : 0) + (inDescription ? 20 : 0) + inBody;
            }
            if (all) hits.push({ entry: entry, score: score });
        }
        hits.sort(function (a, b) { return b.score - a.score || String(a.entry.title).localeCompare(String(b.entry.title), locale); });
        return hits.slice(0, MAX_RESULTS).map(function (hit) {
            return {
                url: hit.entry.url,
                title: hit.entry.title,
                snippet: snippet(hit.entry.body, words[0], locale),
            };
        });
    }

    root.R3Search = { search: search, normalize: normalize, MAX_QUERY: MAX_QUERY };
})(typeof window !== "undefined" ? window : globalThis);

(function () {
    "use strict";
    if (typeof document === "undefined") return;
    const dialog = document.getElementById("search");
    if (!dialog) return;
    const input = dialog.querySelector("input");
    const status = dialog.querySelector(".search-status");
    const list = dialog.querySelector(".search-results");
    const locale = dialog.dataset.lang;
    let entries = null;
    let loading = null;
    let timer = 0;

    function load() {
        if (loading) return loading;
        status.textContent = dialog.dataset.loading;
        loading = fetch(dialog.dataset.index)
            .then(function (response) {
                if (!response.ok) throw new Error("search index: HTTP " + response.status);
                return response.json();
            })
            .then(function (data) {
                entries = data;
                render();
            })
            .catch(function (error) {
                loading = null;
                status.textContent = dialog.dataset.error;
                console.error(error);
            });
        return loading;
    }

    function item(result) {
        const li = document.createElement("li");
        const link = document.createElement("a");
        link.href = result.url;
        const title = document.createElement("span");
        title.className = "search-result-title";
        title.textContent = result.title;
        const text = document.createElement("span");
        text.className = "search-result-text";
        const mark = document.createElement("mark");
        mark.textContent = result.snippet.match;
        text.append(result.snippet.before, mark, result.snippet.after);
        link.append(title, text);
        li.append(link);
        return li;
    }

    function render() {
        if (!entries) return;
        const query = input.value.trim();
        const results = window.R3Search.search(entries, query, locale);
        list.replaceChildren.apply(list, results.map(item));
        status.textContent = query && results.length === 0 ? dialog.dataset.empty : "";
    }

    function open() {
        if (dialog.open) return;
        dialog.showModal();
        input.select();
        load();
    }

    function links() {
        return Array.from(list.querySelectorAll("a"));
    }

    function move(step) {
        const all = [input].concat(links());
        const next = all.indexOf(document.activeElement) + step;
        if (next >= 0 && next < all.length) all[next].focus();
    }

    for (const button of document.querySelectorAll(".search-open")) {
        button.addEventListener("click", open);
    }

    document.addEventListener("keydown", function (event) {
        const target = event.target;
        const typing = target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName);
        const shortcut = (event.key === "/" && !typing) || (event.key === "k" && (event.metaKey || event.ctrlKey));
        if (shortcut && !dialog.open) {
            event.preventDefault();
            open();
        }
    });

    dialog.addEventListener("keydown", function (event) {
        if (event.key === "ArrowDown") { event.preventDefault(); move(1); }
        if (event.key === "ArrowUp") { event.preventDefault(); move(-1); }
    });

    // A click on the backdrop lands on the dialog element itself.
    dialog.addEventListener("click", function (event) {
        if (event.target === dialog) dialog.close();
    });

    dialog.querySelector(".search-close").addEventListener("click", function () {
        dialog.close();
    });

    // Enter in the search box opens the first result.
    dialog.querySelector("form").addEventListener("submit", function (event) {
        event.preventDefault();
        const first = links()[0];
        if (first) window.location.href = first.href;
    });

    input.addEventListener("input", function () {
        window.clearTimeout(timer);
        timer = window.setTimeout(render, 80);
    });
})();
