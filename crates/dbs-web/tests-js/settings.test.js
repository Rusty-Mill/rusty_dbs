// Pure-logic tests for the Settings page helpers in static/app.js.
// Run: node --test crates/dbs-web/tests-js/
"use strict";
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const src = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
function fn(startMarker) {
  const a = src.indexOf(startMarker);
  assert.ok(a >= 0, `marker not found: ${startMarker}`);
  const b = src.indexOf("\n}\n", a) + 3;
  return src.slice(a, b);
}
const ctx = {};
vm.runInNewContext(`${fn("function coerceOption(")}\n${fn("function extraOptions(")}\nthis.coerceOption = coerceOption; this.extraOptions = extraOptions;`, ctx);

test("coerceOption types values and leaves blanks unset", () => {
  assert.strictEqual(ctx.coerceOption("integer", " 42 "), 42);
  assert.strictEqual(ctx.coerceOption("number", "1.5"), 1.5);
  assert.deepStrictEqual(Array.from(ctx.coerceOption("array", "a, b,,c")), ["a", "b", "c"]);
  assert.strictEqual(ctx.coerceOption("string", "x"), "x");
  assert.strictEqual(ctx.coerceOption("string", "   "), undefined);
});

test("extraOptions keeps only keys the schema has no field for", () => {
  const schema = { properties: { community: {}, limit: {} } };
  const extra = ctx.extraOptions({ community: "c", limit: 1, odd: true }, schema);
  assert.deepStrictEqual(JSON.parse(JSON.stringify(extra)), { odd: true });
  assert.deepStrictEqual(JSON.parse(JSON.stringify(ctx.extraOptions({ a: 1 }, undefined))), { a: 1 });
  assert.deepStrictEqual(JSON.parse(JSON.stringify(ctx.extraOptions(undefined, schema))), {});
});
