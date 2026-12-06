// Tests of the theme choice in docs/static/theme.js. Run with `node --test docs/tests/theme.test.mjs`.
// The required behavior: the choice is saved only as "light" or "dark" in the r3v3rs3_docs_theme
// cookie, "system" removes the cookie (RFC 6265: Max-Age=0 expires it), and a cookie value from
// outside never becomes a theme unless it is one of the two names.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const source = readFileSync(new URL("../static/theme.js", import.meta.url), "utf8");
const sandbox = {};
vm.runInNewContext(source, sandbox);
const { read, cookieFor } = sandbox.R3Theme;

test("a saved light or dark theme is read among other cookies", () => {
    assert.equal(read("r3v3rs3_lang=tr; r3v3rs3_docs_theme=dark; other=1"), "dark");
    assert.equal(read("r3v3rs3_docs_theme=light"), "light");
});

test("no cookie, an empty cookie string or a missing value means no saved theme", () => {
    assert.equal(read(""), null);
    assert.equal(read(undefined), null);
    assert.equal(read("r3v3rs3_docs_theme="), null);
    assert.equal(read("r3v3rs3_lang=tr"), null);
});

test("a forged or unknown cookie value is ignored", () => {
    for (const value of ["system", "DARK", "dark2", "<script>", "dark\"", "x".repeat(4096), "light dark"]) {
        assert.equal(read(`r3v3rs3_docs_theme=${value}`), null, value);
    }
});

test("a cookie whose name only contains the theme cookie name is not read", () => {
    assert.equal(read("xr3v3rs3_docs_theme=dark"), null);
    assert.equal(read("r3v3rs3_docs_theme_old=dark"), null);
});

test("a choice is saved for the whole site, sent on same-site requests, and Secure on https", () => {
    assert.equal(cookieFor("dark", true), "r3v3rs3_docs_theme=dark; Path=/; Max-Age=31536000; SameSite=Lax; Secure");
    assert.equal(cookieFor("light", false), "r3v3rs3_docs_theme=light; Path=/; Max-Age=31536000; SameSite=Lax");
});

test("the system choice and any unknown choice expire the saved theme", () => {
    assert.equal(cookieFor("system", true), "r3v3rs3_docs_theme=; Path=/; Max-Age=0; SameSite=Lax; Secure");
    assert.equal(cookieFor("dark; Domain=example.com", true), "r3v3rs3_docs_theme=; Path=/; Max-Age=0; SameSite=Lax; Secure");
});
