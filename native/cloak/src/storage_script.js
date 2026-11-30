/*
 * Browser storage bridge for Noxviola.
 * The tagged-value format and serializer behavior are adapted from
 * Microsoft Playwright 1.65.0, packages/injected/src/storageScript.ts and
 * packages/isomorphic/utilityScriptSerializers.ts.
 * Copyright (c) Microsoft Corporation.
 * SPDX-License-Identifier: Apache-2.0
 * See ../licenses/PLAYWRIGHT-APACHE-2.0.txt and PLAYWRIGHT-NOTICE.txt.
 *
 * Noxviola changes: validate before mutation, preserve explicit null and
 * cyclic data, reject unsupported values, await transaction completion,
 * retain databases when indexedDB is absent, and guard the destination origin.
 */
(() => {
  "use strict";
  const own = (object, key) => Object.prototype.hasOwnProperty.call(object, key);
  const fail = message => { throw new Error(message); };
  const typed = {
    i8: Int8Array, ui8: Uint8Array, ui8c: Uint8ClampedArray,
    i16: Int16Array, ui16: Uint16Array, i32: Int32Array, ui32: Uint32Array,
    f32: Float32Array, f64: Float64Array, bi64: BigInt64Array, bui64: BigUint64Array,
  };
  function bytesToBase64(bytes) {
    const pieces = [];
    for (let start = 0; start < bytes.length; start += 32768) {
      let part = "";
      for (let index = start; index < Math.min(start + 32768, bytes.length); index++)
        part += String.fromCharCode(bytes[index]);
      pieces.push(part);
    }
    return btoa(pieces.join(""));
  }
  function base64ToBytes(value) {
    if (typeof value !== "string") fail("Binary storage payload must be base64");
    let binary;
    try { binary = atob(value); } catch { fail("Binary storage payload is invalid"); }
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index++) bytes[index] = binary.charCodeAt(index);
    if (bytesToBase64(bytes) !== value) fail("Binary storage payload is not canonical base64");
    return bytes;
  }
  function encode(value) {
    const refs = new Map();
    function visit(value) {
      if (value === undefined) return {v: "undefined"};
      if (value === null) return {v: "null"};
      if (typeof value === "number") {
        if (Number.isNaN(value)) return {v: "NaN"};
        if (value === Infinity) return {v: "Infinity"};
        if (value === -Infinity) return {v: "-Infinity"};
        if (Object.is(value, -0)) return {v: "-0"};
        return value;
      }
      if (typeof value === "string" || typeof value === "boolean") return value;
      if (typeof value === "bigint") return {bi: value.toString()};
      if (typeof value !== "object") fail("IndexedDB value type is unsupported");
      if (value instanceof Date) {
        if (!Number.isFinite(value.getTime())) fail("Invalid Date cannot be exported");
        return {d: value.toISOString()};
      }
      if (value instanceof URL) return {u: value.href};
      if (value instanceof RegExp) return {r: {p: value.source, f: value.flags}};
      if (value instanceof Error) {
        if (own(value, "cause") || Object.keys(value).some(key => !["name", "message", "stack"].includes(key)))
          fail("Error properties outside the storage format are unsupported");
        return {e: {n: value.name, m: value.message, s: value.stack || ""}};
      }
      for (const [kind, Constructor] of Object.entries(typed)) {
        if (value instanceof Constructor)
          return {ta: {b: bytesToBase64(new Uint8Array(value.buffer, value.byteOffset, value.byteLength)), k: kind}};
      }
      if (value instanceof ArrayBuffer) return {ab: {b: bytesToBase64(new Uint8Array(value))}};
      if (refs.has(value)) return {ref: refs.get(value)};
      const id = refs.size + 1;
      refs.set(value, id);
      if (value instanceof Map) {
        const entries = [];
        for (const [key, item] of Map.prototype.entries.call(value))
          entries.push({k: visit(key), v: visit(item)});
        return {m: entries, id};
      }
      if (value instanceof Set)
        return {s: Array.from(Set.prototype.values.call(value), visit), id};
      if (Array.isArray(value)) {
        if (Object.keys(value).length !== value.length || Object.keys(value).some((key, index) => key !== String(index)))
          fail("Sparse arrays or extra array properties are outside the storage format");
        return {a: Array.from(value, visit), id};
      }
      const prototype = Object.getPrototypeOf(value);
      if (prototype !== Object.prototype && prototype !== null)
        fail("IndexedDB object type is outside the storage format");
      if (Object.getOwnPropertySymbols(value).length)
        fail("Symbol properties are outside the storage format");
      return {o: Object.keys(value).map(key => ({k: key, v: visit(value[key])})), id};
    }
    return visit(value);
  }
  function decode(encoded) {
    const refs = new Map();
    function visit(value) {
      if (value === null || typeof value !== "object") return value;
      if (Array.isArray(value)) fail("Encoded arrays require a tagged container");
      const keys = Object.keys(value);
      if (own(value, "ref")) {
        if (keys.length !== 1 || !refs.has(value.ref)) fail("Encoded reference is invalid");
        return refs.get(value.ref);
      }
      const tags = keys.filter(key => key !== "id");
      if (tags.length !== 1) fail("Encoded value must have exactly one tag");
      const tag = tags[0], content = value[tag];
      let result;
      if (["a", "o", "m", "s"].includes(tag)) {
        if (keys.length !== 2 || !Number.isSafeInteger(value.id) || value.id < 1 || refs.has(value.id))
          fail("Encoded container ID is invalid");
        result = tag === "a" ? [] : tag === "o" ? {} : tag === "m" ? new Map() : new Set();
        refs.set(value.id, result);
        if (!Array.isArray(content)) fail("Encoded container contents must be an array");
        const propertyNames = new Set();
        for (const item of content) {
          if (tag === "a") result.push(visit(item));
          else if (tag === "s") result.add(visit(item));
          else {
            if (!item || typeof item !== "object" || Object.keys(item).length !== 2 || !own(item, "k") || !own(item, "v"))
              fail("Encoded entry is invalid");
            if (tag === "m") result.set(visit(item.k), visit(item.v));
            else {
              if (typeof item.k !== "string" || propertyNames.has(item.k)) fail("Encoded object key is invalid");
              propertyNames.add(item.k);
              Object.defineProperty(result, item.k, {value: visit(item.v), writable: true, enumerable: true, configurable: true});
            }
          }
        }
        return result;
      }
      if (keys.length !== 1) fail("Encoded scalar has unexpected fields");
      function fields(names) {
        if (!content || typeof content !== "object" || Object.keys(content).length !== names.length ||
            names.some(name => !own(content, name) || typeof content[name] !== "string"))
          fail("Encoded scalar payload is invalid");
      }
      if (tag === "v") {
        switch (content) {
          case "undefined": return undefined;
          case "null": return null;
          case "NaN": return NaN;
          case "Infinity": return Infinity;
          case "-Infinity": return -Infinity;
          case "-0": return -0;
          default: fail("Encoded special value is unsupported");
        }
      }
      if (tag === "d") {
        if (typeof content !== "string") fail("Encoded date is invalid");
        const date = new Date(content);
        if (!Number.isFinite(date.getTime())) fail("Encoded date is invalid");
        return date;
      }
      if (tag === "u") {
        if (typeof content !== "string") fail("Encoded URL is invalid");
        try { return new URL(content); } catch { fail("Encoded URL is invalid"); }
      }
      if (tag === "bi") {
        if (typeof content !== "string" || !/^-?[0-9]+$/.test(content)) fail("Encoded BigInt is invalid");
        return BigInt(content);
      }
      if (tag === "e") {
        fields(["n", "m", "s"]);
        const error = new Error(content.m);
        error.name = content.n; error.stack = content.s;
        return error;
      }
      if (tag === "r") {
        fields(["p", "f"]);
        try { return new RegExp(content.p, content.f); } catch { fail("Encoded regular expression is invalid"); }
      }
      if (tag === "ab") { fields(["b"]); return base64ToBytes(content.b).buffer; }
      if (tag === "ta") {
        fields(["b", "k"]);
        const Constructor = typed[content.k];
        if (!Constructor) fail("Encoded typed-array kind is unsupported");
        const bytes = base64ToBytes(content.b);
        if (bytes.byteLength % Constructor.BYTES_PER_ELEMENT) fail("Encoded typed-array size is invalid");
        return new Constructor(bytes.buffer);
      }
      fail("Encoded value tag is unsupported");
    }
    return visit(encoded);
  }
  function plainJson(value, seen = new Set()) {
    if (value === null || typeof value === "string" || typeof value === "boolean") return true;
    if (typeof value === "number") return Number.isFinite(value) && !Object.is(value, -0);
    if (!value || typeof value !== "object" || seen.has(value)) return false;
    seen.add(value);
    if (Array.isArray(value))
      return Object.keys(value).length === value.length && Object.keys(value).every((key, index) => key === String(index)) && value.every(item => plainJson(item, seen));
    if (Object.getPrototypeOf(value) !== Object.prototype && Object.getPrototypeOf(value) !== null) return false;
    return !Object.getOwnPropertySymbols(value).length && Object.keys(value).every(key => plainJson(value[key], seen));
  }
  function recordField(record, name, value) {
    if (plainJson(value)) record[name] = value;
    else record[name + "Encoded"] = encode(value);
  }
  function requestResult(request, operation) {
    const result = new Promise((resolve, reject) => {
      let settled = false;
      request.addEventListener("success", () => {
        if (settled) { if (request.result && typeof request.result.close === "function") request.result.close(); return; }
        settled = true; resolve(request.result);
      });
      request.addEventListener("error", () => {
        if (!settled) { settled = true; reject(new Error(operation + " failed")); }
      });
      request.addEventListener("blocked", () => {
        if (!settled) { settled = true; reject(new Error(operation + " is blocked by another connection; close related pages before retrying")); }
      });
      request.addEventListener("upgradeneeded", () => {
        if (settled && request.transaction) request.transaction.abort();
      });
    });
    result.catch(() => {});
    return result;
  }
  function transactionResult(transaction) {
    const result = new Promise((resolve, reject) => {
      transaction.addEventListener("complete", resolve, {once: true});
      transaction.addEventListener("abort", () => reject(new Error("IndexedDB transaction aborted")), {once: true});
      transaction.addEventListener("error", () => reject(new Error("IndexedDB transaction failed")), {once: true});
    });
    // A request can fail before the caller reaches the transaction await.
    result.catch(() => {});
    return result;
  }
  function keyPath(object) {
    return own(object, "keyPathArray") ? object.keyPathArray : object.keyPath;
  }
  function checkedPath(path) {
    const identifier = /^[$_\p{ID_Start}][$\u200C\u200D\p{ID_Continue}]*$/u;
    const valid = value => typeof value === "string" && (value === "" || value.split(".").every(part => identifier.test(part)));
    if (!(Array.isArray(path) ? path.every(valid) : path === undefined || valid(path)))
      fail("IndexedDB key path is invalid");
  }
  function readPath(value, path) {
    if (Array.isArray(path)) return path.map(part => readPath(value, part));
    if (path === "") return value;
    for (const part of path.split(".")) {
      if (value == null || !own(Object(value), part)) return undefined;
      value = value[part];
    }
    return value;
  }
  function writePath(value, path, key) {
    const parts = path.split(".");
    for (const part of parts.slice(0, -1)) {
      if (!value || typeof value !== "object") fail("Generated key cannot be assigned to the record");
      if (!own(value, part)) Object.defineProperty(value, part, {value: {}, enumerable: true, writable: true, configurable: true});
      value = value[part];
    }
    if (!value || typeof value !== "object") fail("Generated key cannot be assigned to the record");
    Object.defineProperty(value, parts[parts.length - 1], {value: key, enumerable: true, writable: true, configurable: true});
  }
  function validKey(key) {
    try { indexedDB.cmp(key, key); return true; } catch { return false; }
  }
  function insertUnique(keys, key, owner) {
    let low = 0, high = keys.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      const comparison = indexedDB.cmp(keys[middle].key, key);
      if (comparison < 0) low = middle + 1; else high = middle;
    }
    if (low < keys.length && indexedDB.cmp(keys[low].key, key) === 0) {
      if (keys[low].owner !== owner) fail("IndexedDB state contains duplicate keys for a unique constraint");
      return;
    }
    keys.splice(low, 0, {key, owner});
  }
  function prepareDatabase(database) {
    const stores = database.stores.map(store => {
      const path = keyPath(store);
      checkedPath(path);
      for (const index of store.indexes) checkedPath(keyPath(index));
      let generator = 1;
      const primaryKeys = [], uniqueIndexes = store.indexes.map(() => []);
      const records = store.records.map((record, number) => {
        let value = own(record, "value") ? record.value : decode(record.valueEncoded);
        let key = own(record, "key") ? record.key : own(record, "keyEncoded") ? decode(record.keyEncoded) : undefined;
        try { value = structuredClone(value); if (key !== undefined) key = structuredClone(key); }
        catch { fail("IndexedDB record cannot be cloned for storage"); }
        if (path !== undefined) key = readPath(value, path);
        if (key === undefined && store.autoIncrement) {
          if (!Number.isSafeInteger(generator)) fail("IndexedDB automatic key generator is exhausted");
          key = generator++;
          if (path !== undefined) writePath(value, path, key);
        }
        if (!validKey(key)) fail("IndexedDB record key is invalid");
        if (store.autoIncrement && typeof key === "number" && key >= generator) generator = Math.floor(key) + 1;
        insertUnique(primaryKeys, key, number);
        store.indexes.forEach((index, indexNumber) => {
          if (!index.unique) return;
          const candidate = readPath(value, keyPath(index));
          for (const item of index.multiEntry && Array.isArray(candidate) ? candidate : [candidate])
            if (validKey(item)) insertUnique(uniqueIndexes[indexNumber], item, number);
        });
        return {value, key};
      });
      return {schema: store, path, records};
    });
    return {schema: database, stores};
  }
  async function collectDatabase(info) {
    const db = await requestResult(indexedDB.open(info.name, info.version), "Opening IndexedDB");
    try {
      const names = Array.from(db.objectStoreNames);
      if (!names.length) return {name: db.name, version: db.version, stores: []};
      const transaction = db.transaction(names, "readonly"), finished = transactionResult(transaction);
      const stores = await Promise.all(names.map(async name => {
        const store = transaction.objectStore(name);
        // Issue both requests before yielding, keeping one consistent read transaction.
        const values = requestResult(store.getAll(), "Reading IndexedDB records");
        const keys = requestResult(store.getAllKeys(), "Reading IndexedDB keys");
        const [allValues, allKeys] = await Promise.all([values, keys]);
        if (allValues.length !== allKeys.length) fail("IndexedDB key/value snapshot changed unexpectedly");
        const records = allValues.map((value, index) => {
          const record = {};
          if (store.keyPath === null) recordField(record, "key", allKeys[index]);
          recordField(record, "value", value);
          return record;
        });
        const indexes = Array.from(store.indexNames, name => {
          const index = store.index(name);
          return {name: index.name, ...(Array.isArray(index.keyPath) ? {keyPathArray: index.keyPath} : {keyPath: index.keyPath}), multiEntry: index.multiEntry, unique: index.unique};
        });
        return {name, autoIncrement: store.autoIncrement, ...(store.keyPath === null ? {} : Array.isArray(store.keyPath) ? {keyPathArray: store.keyPath} : {keyPath: store.keyPath}), records, indexes};
      }));
      await finished;
      return {name: db.name, version: db.version, stores};
    } finally { db.close(); }
  }
  async function restoreDatabase(plan) {
    const opening = indexedDB.open(plan.schema.name, plan.schema.version);
    const opened = requestResult(opening, "Creating IndexedDB");
    opening.addEventListener("upgradeneeded", () => {
      try {
        for (const store of plan.stores) {
          const created = opening.result.createObjectStore(store.schema.name, {autoIncrement: store.schema.autoIncrement, keyPath: store.path});
          for (const index of store.schema.indexes)
            created.createIndex(index.name, keyPath(index), {unique: index.unique, multiEntry: index.multiEntry});
        }
      } catch { try { if (opening.transaction) opening.transaction.abort(); } catch {} }
    });
    const db = await opened;
    try {
      if (!plan.stores.length) return;
      const transaction = db.transaction(plan.stores.map(store => store.schema.name), "readwrite"), finished = transactionResult(transaction);
      try {
        const pending = [];
        for (const store of plan.stores) {
          const objectStore = transaction.objectStore(store.schema.name);
          for (const record of store.records)
            pending.push(requestResult(store.path === undefined ? objectStore.add(record.value, record.key) : objectStore.add(record.value), "Writing IndexedDB record"));
        }
        await Promise.all(pending);
        await finished;
      } catch (error) {
        try { transaction.abort(); } catch {}
        await finished.catch(() => {});
        throw error;
      }
    } finally { db.close(); }
  }
  async function exportState(includeIndexedDb) {
    const local = [];
    for (let index = 0; index < localStorage.length; index++) {
      const name = localStorage.key(index);
      if (name !== null) local.push({name, value: localStorage.getItem(name)});
    }
    const result = {origin: location.origin, localStorage: local};
    if (includeIndexedDb) {
      if (!indexedDB.databases) fail("IndexedDB database enumeration is unavailable");
      result.indexedDB = await Promise.all((await indexedDB.databases()).map(collectDatabase));
    }
    return result;
  }
  async function restoreState(state) {
    if (new URL(state.origin).origin !== location.origin) fail("Storage restore origin does not match the helper page");
    // Decode and preflight every database before clearing any stored data.
    if (own(state, "indexedDB")) {
      if (!indexedDB.databases) fail("IndexedDB database enumeration is unavailable");
      const plans = state.indexedDB.map(prepareDatabase);
      for (const database of await indexedDB.databases())
        await requestResult(indexedDB.deleteDatabase(database.name), "Deleting existing IndexedDB");
      for (const plan of plans) await restoreDatabase(plan);
    }
    for (const entry of state.localStorage) localStorage.setItem(entry.name, entry.value);
  }
  return {encode, decode, exportState, restoreState};
})()
