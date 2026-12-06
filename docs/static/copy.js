// A copy button on every code block of the reading column. The button sits in a wrapper around the
// pre element, so it stays in place when the block scrolls sideways and its own label is never part
// of the copied text. The labels come from the data attributes of this script tag.
(function () {
    "use strict";
    const labels = document.currentScript.dataset;
    const RESET_AFTER = 2000;
    // A failed copy selects the code, so the label names the keys that copy a selection.
    const COPY_KEYS = /Macintosh|iPhone|iPad/.test(navigator.userAgent) ? "⌘C" : "Ctrl+C";

    function attach(pre) {
        const wrapper = document.createElement("div");
        wrapper.className = "code-block";
        pre.replaceWith(wrapper);
        wrapper.append(pre);

        const button = document.createElement("button");
        button.type = "button";
        button.className = "copy-button";
        button.textContent = labels.copy;
        wrapper.append(button);

        let timer = 0;
        function show(text, state) {
            button.textContent = text;
            button.dataset.state = state;
            window.clearTimeout(timer);
            timer = window.setTimeout(function () {
                button.textContent = labels.copy;
                delete button.dataset.state;
            }, RESET_AFTER);
        }

        // The reader can still copy by hand: the code is selected and the label says how.
        function fail(code) {
            window.getSelection().selectAllChildren(code);
            show(labels.failed.replace("{keys}", COPY_KEYS), "failed");
        }

        button.addEventListener("click", function () {
            const code = pre.querySelector("code") || pre;
            // The Clipboard API exists only in a secure context; without it the copy fails visibly.
            if (!navigator.clipboard) {
                fail(code);
                return;
            }
            navigator.clipboard.writeText(code.innerText).then(
                function () { show(labels.copied, "copied"); },
                function (error) {
                    fail(code);
                    console.error(error);
                },
            );
        });
    }

    for (const pre of document.querySelectorAll(".prose pre")) {
        attach(pre);
    }
})();
