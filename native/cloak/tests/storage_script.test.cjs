// Browser-payload unit tests. The IndexedDB model is fake-indexeddb 6.2.4;
// actual browser/context acceptance is the ignored Rust storage gate.
// Run with NODE_PATH pointing to the task-owned installation of that exact dev dependency.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const path = require("node:path");
const { IDBFactory, IDBObjectStore } = require(process.env.NOXVIOLA_TEST_INDEXEDDB_SHIM || "fake-indexeddb");
const source = fs.readFileSync(path.join(__dirname, "../src/storage_script.js"), "utf8");
const bridge = vm.runInThisContext(source, { filename: "storage_script.js" });

function reset() {
  global.indexedDB = new IDBFactory();
  global.location = { origin: "https://storage.example" };
  const values = new Map();
  global.localStorage = {
    get length() { return values.size; },
    key(index) { return [...values.keys()][index] ?? null; },
    getItem(name) { return values.get(name) ?? null; },
    setItem(name, value) { values.set(String(name), String(value)); },
    clear() { values.clear(); },
  };
}
function requested(request) {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}
function committed(transaction) {
  return new Promise((resolve, reject) => {
    transaction.oncomplete = resolve;
    transaction.onabort = () => reject(transaction.error || new Error("aborted"));
    transaction.onerror = () => reject(transaction.error);
  });
}
async function database(name, version, upgrade) {
  const opening = indexedDB.open(name, version);
  opening.onupgradeneeded = () => upgrade(opening.result);
  return requested(opening);
}
async function seed() {
  reset();
  localStorage.setItem("token", "private-fixture-token");
  const db = await database("firebaseLocalStorageDb", 7, db => {
    db.createObjectStore("records");
    const auth = db.createObjectStore("auth", { keyPath: ["tenant", "id"] });
    auth.createIndex("by-id", "id", { unique: true });
    auth.createIndex("by-tags", "tags", { multiEntry: true });
    db.createObjectStore("automatic", { autoIncrement: true });
    db.createObjectStore("empty", { keyPath: "id" });
  });
  const transaction = db.transaction(["records", "auth", "automatic"], "readwrite");
  const done = committed(transaction);
  const records = transaction.objectStore("records");
  records.add(false, 0);
  records.add(null, "");
  records.add("", "empty");
  records.add(new Date("2026-11-29T12:34:56.000Z"), "date");
  records.add(new Uint8Array([0, 1, 255]), "binary");
  records.add(9007199254740993000001n, "bigint");
  const cycle = { name: "cycle", map: new Map(), set: new Set() };
  cycle.self = cycle;
  cycle.map.set(cycle, "identity");
  cycle.set.add(cycle);
  records.add(cycle, "cycle");
  transaction.objectStore("auth").add({ tenant: "one", id: "user", token: "fixture", tags: ["a", "b"] });
  transaction.objectStore("automatic").add("existing", 10);
  await done;
  db.close();
  const empty = await database("empty-database", 2, () => {});
  empty.close();
}

test("tagged codec preserves cycles, maps, sets, dates, binary, BigInt and prototype data", () => {
  const root = { date: new Date("2026-11-29T00:00:00.000Z"), bytes: new Uint16Array([1, 65535]), bigint: -9007199254740993n, special: [undefined, null, NaN, Infinity, -Infinity, -0] };
  root.self = root;
  root.map = new Map([[root, "self"]]);
  root.set = new Set([root]);
  Object.defineProperty(root, "__proto__", { value: { retained: true }, enumerable: true });
  const restored = bridge.decode(JSON.parse(JSON.stringify(bridge.encode(root))));
  assert.equal(restored.self, restored);
  assert.equal(restored.map.get(restored), "self");
  assert(restored.set.has(restored));
  assert.equal(restored.date.toISOString(), root.date.toISOString());
  assert.deepEqual(restored.bytes, root.bytes);
  assert.equal(restored.bigint, root.bigint);
  assert.deepEqual(restored.special, root.special);
  assert.equal(Object.getPrototypeOf(restored), Object.prototype);
  assert.equal(Object.hasOwn(restored, "__proto__"), true);
  assert.deepEqual(restored.__proto__, { retained: true });
});

test("unsupported values and malformed tags fail without revealing stored contents", () => {
  for (const value of [{ ref: 1 }, { fn: "private" }, { ta: { k: "private", b: "" } }, { bi: "private" }, { v: "private" }])
    assert.throws(() => bridge.decode(value), error => !error.message.includes("private"));
  assert.throws(() => bridge.encode(new Blob(["private"])), /outside the storage format/);
  const sparse = [];
  sparse.length = 2;
  sparse[0] = "first";
  sparse.extra = "private";
  assert.throws(() => bridge.encode(sparse), /outside the storage format/);
});

test("IndexedDB snapshot restores full schemas and values into a fresh partition", async () => {
  await seed();
  const snapshot = await bridge.exportState(true);
  const records = snapshot.indexedDB.find(db => db.name === "firebaseLocalStorageDb").stores.find(store => store.name === "records").records;
  assert(records.some(record => record.key === 0 && record.value === false));
  assert(records.some(record => record.key === "" && Object.hasOwn(record, "value") && record.value === null));
  assert(snapshot.indexedDB.some(db => db.name === "empty-database" && db.stores.length === 0));
  reset();
  await bridge.restoreState(JSON.parse(JSON.stringify(snapshot)));
  assert.deepEqual(await bridge.exportState(true), snapshot);
  const db = await database("firebaseLocalStorageDb", 7, () => assert.fail("schema should exist"));
  const transaction = db.transaction(["records", "automatic"], "readwrite"), done = committed(transaction);
  const cycle = await requested(transaction.objectStore("records").get("cycle"));
  assert.equal(cycle.self, cycle);
  assert.equal(cycle.map.get(cycle), "identity");
  assert(cycle.set.has(cycle));
  assert.equal(await requested(transaction.objectStore("automatic").add("next")), 11);
  await done;
  db.close();
});

test("omitted IndexedDB preserves data, explicit empty clears it, and local storage merges", async () => {
  await seed();
  const original = (await bridge.exportState(true)).indexedDB;
  const state = { origin: location.origin, localStorage: [{ name: "new", value: "value" }] };
  await bridge.restoreState(state);
  assert.deepEqual((await bridge.exportState(true)).indexedDB, original);
  assert.equal(localStorage.getItem("token"), "private-fixture-token");
  assert.equal(localStorage.getItem("new"), "value");
  await bridge.restoreState({ ...state, indexedDB: [] });
  assert.deepEqual(await indexedDB.databases(), []);
  assert(!Object.hasOwn(await bridge.exportState(false), "indexedDB"));
});

test("origin, decoding and unique-key failures leave existing data untouched", async () => {
  await seed();
  const original = await bridge.exportState(true);
  await assert.rejects(bridge.restoreState({ ...original, origin: "https://other.example" }), /origin/);
  const invalid = structuredClone(original);
  const records = invalid.indexedDB.find(db => db.name === "firebaseLocalStorageDb").stores.find(store => store.name === "records").records;
  records.push({ key: "invalid", valueEncoded: { ref: 999 } });
  await assert.rejects(bridge.restoreState(invalid), /reference/);
  assert.deepEqual(await bridge.exportState(true), original);
  const duplicate = structuredClone(original);
  const store = duplicate.indexedDB.find(db => db.name === "firebaseLocalStorageDb").stores.find(store => store.name === "auth");
  store.records.push({ value: { tenant: "two", id: "user" } });
  await assert.rejects(bridge.restoreState(duplicate), /unique constraint/);
  assert.deepEqual(await bridge.exportState(true), original);
});

test("restore waits for transaction commit and reports abort after request success", async () => {
  reset();
  const add = IDBObjectStore.prototype.add;
  IDBObjectStore.prototype.add = function(...args) {
    const request = add.apply(this, args);
    const transaction = this.transaction;
    request.addEventListener("success", () => transaction.abort(), { once: true });
    return request;
  };
  try {
    await assert.rejects(bridge.restoreState({
      origin: location.origin, localStorage: [],
      indexedDB: [{ name: "abort-fixture", version: 1, stores: [{ name: "store", autoIncrement: false, indexes: [], records: [{ key: 0, value: false }] }] }],
    }), /transaction aborted/);
  } finally {
    IDBObjectStore.prototype.add = add;
  }
});
