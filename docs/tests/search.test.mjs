// Tests of the site search in docs/static/search.js. Run with `node --test docs/tests/search.test.mjs`.
// The expected values come from what a reader of the documentation needs from a search box, not
// from the output of the code.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const source = readFileSync(new URL("../static/search.js", import.meta.url), "utf8");
const context = {};
context.globalThis = context;
vm.runInNewContext(source, context);
const { MAX_QUERY } = context.R3Search;
// Arrays made inside the vm context have another prototype; a JSON copy brings the plain result
// data into this realm so deepStrictEqual compares the values only.
const search = (...args) => JSON.parse(JSON.stringify(context.R3Search.search(...args)));

const page = (title, body, description = null) => ({ url: `https://example.com/${title}/`, title, description, body });

test("a term deep in a long page is found, not only near the start of the body", () => {
    const entries = [page("Proxies", `${"routing ".repeat(4000)}sticky sessions keep a client on one upstream`)];
    const results = search(entries, "sticky", "en");
    assert.equal(results.length, 1);
    assert.equal(results[0].snippet.match.toLowerCase(), "sticky");
});

test("Turkish lower case: izin finds İzin and İZİN finds izin", () => {
    const entries = [page("Sunucu", "İzin verilen kaynaklar"), page("Portlar", "Bu port için izin gerekir")];
    assert.deepEqual(search(entries, "izin", "tr").map((r) => r.title).sort(), ["Portlar", "Sunucu"]);
    assert.deepEqual(search(entries, "İZİN", "tr").map((r) => r.title).sort(), ["Portlar", "Sunucu"]);
});

test("every word of the query must appear, with ş and ı compared as written", () => {
    const entries = [page("Proxy'ler", "Yönlendirme Kuralı ekleyin"), page("Portlar", "Yönlendirme yok")];
    assert.deepEqual(search(entries, "yönlendirme kuralı", "tr").map((r) => r.title), ["Proxy'ler"]);
    assert.deepEqual(search(entries, "kurali", "tr"), []);
});

test("a page whose title holds the term ranks above a page that only mentions it", () => {
    const entries = [page("Ports", "Ports are listed. ports ports ports"), page("Certificates", "an ACME certificate"), page("ACME", "Let's Encrypt")];
    assert.equal(search(entries, "acme", "en")[0].title, "ACME");
});

test("a query that matches nothing and an empty query return no results", () => {
    const entries = [page("Ports", "listening ports")];
    assert.deepEqual(search(entries, "zzqx", "en"), []);
    assert.deepEqual(search(entries, "   ", "en"), []);
    assert.deepEqual(search(entries, undefined, "en"), []);
});

test("regular expression characters in the query are matched as text", () => {
    const entries = [page("Proxies", "a regex such as ^api-\\d+\\.example\\.com$ selects hosts"), page("Ports", "no pattern")];
    assert.deepEqual(search(entries, "^api-\\d+", "en").map((r) => r.title), ["Proxies"]);
    assert.deepEqual(search(entries, "a.*(", "en"), []);
});

test("an oversized query is cut at the limit, so words past it are ignored", () => {
    const entries = [page("Ports", "ports")];
    const query = `${"ports".padEnd(MAX_QUERY, " ")}zzqx`;
    assert.deepEqual(search(entries, query, "en").map((r) => r.title), ["Ports"]);
    assert.deepEqual(search(entries, "x".repeat(100000), "en"), []);
});

test("a missing field is empty text: the word null does not match a page without a description", () => {
    // Zola writes `"description": null` for every page without a description.
    const entries = [{ url: "https://example.com/a/", title: "Ports", description: null, body: null }, page("Storage", "a null value")];
    assert.deepEqual(search(entries, "null", "en").map((r) => r.title), ["Storage"]);
    assert.deepEqual(search(entries, "ports", "en").map((r) => r.title), ["Ports"]);
});
