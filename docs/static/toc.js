// Marks the heading the reader is at in every headings list of the page (the right column and the
// drawer): the last heading above the top quarter of the viewport.
(function () {
    "use strict";
    const links = Array.from(document.querySelectorAll(".toc a"));
    if (links.length === 0) return;
    const targets = links
        .map(function (link) { return document.getElementById(decodeURIComponent(link.hash.slice(1))); })
        .filter(Boolean);
    if (targets.length === 0) return;

    function mark() {
        const line = window.innerHeight / 4;
        let current = targets[0];
        for (const target of targets) {
            if (target.getBoundingClientRect().top <= line) current = target;
        }
        for (const link of links) {
            const here = decodeURIComponent(link.hash.slice(1)) === current.id;
            link.classList.toggle("is-current", here);
            if (here) link.setAttribute("aria-current", "location");
            else link.removeAttribute("aria-current");
        }
    }

    document.addEventListener("scroll", mark, { passive: true });
    mark();
})();
