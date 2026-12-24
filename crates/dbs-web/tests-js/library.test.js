// Pure-logic tests for static/library.js. Run: node --test crates/dbs-web/tests-js/
"use strict";
const test = require("node:test");
const assert = require("node:assert");
const { flattenJson, diffRaw, parseSaved, withSaved } = require("../static/library.js");

test("flattenJson paths nested objects and arrays", () => {
  const paths = (v) => Object.values(flattenJson(v)).map((e) => [e.path, e.value]);
  assert.deepStrictEqual(paths({ a: { b: 1 }, c: [2, { d: 3 }], e: {} }),
    [["a.b", 1], ["c[0]", 2], ["c[1].d", 3], ["e", {}]]);
  assert.deepStrictEqual(paths(null), [["$", null]]);
});

test("diffRaw reports added, removed and changed fields only", () => {
  const d = diffRaw({ a: 1, b: 2, c: { x: 1 } }, { a: 1, b: 3, c: { x: 1, y: 2 }, n: 0 });
  assert.deepStrictEqual(d, [
    { path: "b", kind: "changed", before: 2, after: 3 },
    { path: "c.y", kind: "added", after: 2 },
    { path: "n", kind: "added", after: 0 },
  ]);
  assert.deepStrictEqual(diffRaw({ a: 1 }, {}), [{ path: "a", kind: "removed", before: 1 }]);
  assert.deepStrictEqual(diffRaw({ a: 1 }, { a: 1 }), []);
});

test("diffRaw keeps dotted keys distinct from nested ones and survives __proto__", () => {
  const d = diffRaw(JSON.parse('{"a.b":1,"a":{"b":2},"__proto__":1}'), JSON.parse('{"a.b":3,"a":{"b":2},"__proto__":1}'));
  assert.deepStrictEqual(d, [{ path: "a.b", kind: "changed", before: 1, after: 3 }]);
});

test("parseSaved tolerates junk; withSaved replaces by name", () => {
  assert.deepStrictEqual(parseSaved("not json"), []);
  assert.deepStrictEqual(parseSaved('{"a":1}'), []);
  assert.deepStrictEqual(parseSaved('[{"name":"x"},{"name":"y","filters":{}}]'), [{ name: "y", filters: {} }]);
  const l = withSaved(withSaved([], "a", { q: "1" }), "a", { q: "2" });
  assert.deepStrictEqual(l, [{ name: "a", filters: { q: "2" } }]);
});
