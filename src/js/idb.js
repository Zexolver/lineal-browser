// IndexedDB, written over what dom.js hands it (`__idbLib`). Databases live in memory here.
// Where the page can keep them (`lib.save`, `lib.load`, `lib.names`), a database that a
// transaction changed is handed over as a plain object soon after (at most once a second), and
// one not yet seen is read back from there.
//
// Requests run one after another, each in a task of its own (a zero-delay timer), so that the
// promise reactions of the one before (which is how libraries wait for them) have run and may
// add more. A transaction commits once a task finds nothing left for it to do.
(function (global, lib) {
  "use strict";
  delete global.__idbLib;
  const { clone, define, handlerProps } = lib;

  // ---- keys -----------------------------------------------------------------------------------
  const keyType = (k) => {
    if (typeof k === "number") return Number.isNaN(k) ? 0 : 1;
    if (k instanceof Date) return Number.isNaN(k.getTime()) ? 0 : 2;
    if (typeof k === "string") return 3;
    if (k instanceof ArrayBuffer || ArrayBuffer.isView(k)) return 4;
    if (Array.isArray(k)) return 5;
    return 0;
  };
  const bytesOf = (k) => (k instanceof ArrayBuffer ? new Uint8Array(k) : new Uint8Array(k.buffer, k.byteOffset, k.byteLength));
  const validKey = (k, seen) => {
    const t = keyType(k);
    if (t !== 5) return t !== 0;
    seen = seen || new Set();
    if (seen.has(k)) return false;
    seen.add(k);
    for (let i = 0; i < k.length; i++) if (!(i in k) || !validKey(k[i], seen)) return false;
    return true;
  };
  const dataError = (what) => new DOMException(what + " is not a valid key", "DataError");
  // A key as stored: a copy that later changes to the caller's object cannot reach.
  const ownKey = (k) => {
    if (!validKey(k)) throw dataError(String(k));
    const t = keyType(k);
    if (t === 2) return new Date(k.getTime());
    if (t === 4) return bytesOf(k).slice().buffer;
    if (t === 5) return k.map(ownKey);
    return k;
  };
  const cmp = (a, b) => {
    const ta = keyType(a), tb = keyType(b);
    if (ta !== tb) return ta < tb ? -1 : 1;
    switch (ta) {
      case 1: return a < b ? -1 : a > b ? 1 : 0;
      case 2: return Math.sign(a.getTime() - b.getTime());
      case 3: return a < b ? -1 : a > b ? 1 : 0;
      case 4: {
        const x = bytesOf(a), y = bytesOf(b);
        for (let i = 0; i < Math.min(x.length, y.length); i++) if (x[i] !== y[i]) return x[i] < y[i] ? -1 : 1;
        return Math.sign(x.length - y.length);
      }
      default: {
        for (let i = 0; i < Math.min(a.length, b.length); i++) { const c = cmp(a[i], b[i]); if (c) return c; }
        return Math.sign(a.length - b.length);
      }
    }
  };

  class IDBKeyRange {
    constructor(lower, upper, lowerOpen, upperOpen) {
      this.lower = lower; this.upper = upper; this.lowerOpen = !!lowerOpen; this.upperOpen = !!upperOpen;
    }
    static only(k) { k = ownKey(k); return new IDBKeyRange(k, k, false, false); }
    static lowerBound(k, open) { return new IDBKeyRange(ownKey(k), undefined, open, true); }
    static upperBound(k, open) { return new IDBKeyRange(undefined, ownKey(k), true, open); }
    static bound(lower, upper, lowerOpen, upperOpen) {
      lower = ownKey(lower); upper = ownKey(upper);
      const c = cmp(lower, upper);
      if (c > 0 || (c === 0 && (lowerOpen || upperOpen))) throw new DOMException("The lower bound is above the upper", "DataError");
      return new IDBKeyRange(lower, upper, lowerOpen, upperOpen);
    }
    includes(k) {
      k = ownKey(k);
      if (this.lower !== undefined) { const c = cmp(k, this.lower); if (c < 0 || (c === 0 && this.lowerOpen)) return false; }
      if (this.upper !== undefined) { const c = cmp(k, this.upper); if (c > 0 || (c === 0 && this.upperOpen)) return false; }
      return true;
    }
  }
  // A query (key, range, or nothing) as a range; null means everything.
  const rangeOf = (query) => (query === undefined || query === null ? null : query instanceof IDBKeyRange ? query : IDBKeyRange.only(query));
  const inRange = (range, k) => !range || range.includes(k);

  // ---- key paths --------------------------------------------------------------------------------
  const validKeyPath = (p) => (Array.isArray(p) ? p.length > 0 && p.every((x) => typeof x === "string" && validKeyPath(x)) : typeof p === "string" && (p === "" || p.split(".").every((part) => /^[$_\p{L}][$_\p{L}\p{N}]*$/u.test(part))));
  const evaluate = (value, path) => {
    if (Array.isArray(path)) { const out = []; for (const p of path) { const k = evaluate(value, p); if (k === undefined) return undefined; out.push(k); } return out; }
    if (path === "") return value;
    let v = value;
    for (const part of path.split(".")) {
      if (v === null || v === undefined) return undefined;
      if (part === "length" && (typeof v === "string" || Array.isArray(v))) v = v.length;
      else if (typeof v === "object" || typeof v === "string") { if (!(part in Object(v))) return undefined; v = v[part]; }
      else return undefined;
    }
    return v;
  };
  const inject = (value, path, key) => {
    const parts = path.split(".");
    let v = value;
    for (const part of parts.slice(0, -1)) { if (v[part] === undefined) v[part] = {}; v = v[part]; }
    v[parts[parts.length - 1]] = key;
  };

  // ---- what is stored ---------------------------------------------------------------------------
  // A sorted list of { key, ... }: found by binary search.
  const find = (list, key, by = "key") => {
    let lo = 0, hi = list.length;
    while (lo < hi) { const mid = (lo + hi) >> 1; if (cmp(list[mid][by], key) < 0) lo = mid + 1; else hi = mid; }
    return lo;
  };
  const indexEntryCmp = (a, b) => cmp(a.key, b.key) || cmp(a.primaryKey, b.primaryKey);
  const findEntry = (entries, key, primaryKey) => {
    let lo = 0, hi = entries.length;
    while (lo < hi) { const mid = (lo + hi) >> 1; if (indexEntryCmp(entries[mid], { key, primaryKey }) < 0) lo = mid + 1; else hi = mid; }
    return lo;
  };
  const makeStore = (name, keyPath, autoIncrement) => ({ name, keyPath, autoIncrement, current: 1, records: [], indexes: new Map() });
  const copyStore = (s) => {
    const indexes = new Map();
    for (const [n, ix] of s.indexes) indexes.set(n, Object.assign({}, ix, { entries: ix.entries.slice() }));
    return Object.assign({}, s, { records: s.records.slice(), indexes });
  };
  // The keys a record files under in an index (several for a multiEntry array).
  const indexKeys = (ix, value) => {
    const k = evaluate(value, ix.keyPath);
    if (k === undefined) return [];
    if (ix.multiEntry && Array.isArray(k)) { const out = []; for (const x of k) if (validKey(x) && !out.some((y) => cmp(x, y) === 0)) out.push(ownKey(x)); return out; }
    return validKey(k) ? [ownKey(k)] : [];
  };
  const addToIndex = (ix, key, value) => {
    for (const k of indexKeys(ix, value)) {
      if (ix.unique) { const at = find(ix.entries, k); if (at < ix.entries.length && cmp(ix.entries[at].key, k) === 0) throw new DOMException("An index entry for that key already exists", "ConstraintError"); }
      ix.entries.splice(findEntry(ix.entries, k, key), 0, { key: k, primaryKey: key });
    }
  };
  const removeFromIndexes = (store, key) => {
    for (const ix of store.indexes.values()) ix.entries = ix.entries.filter((e) => cmp(e.primaryKey, key) !== 0);
  };

  const databases = new Map(); // name -> { name, version, stores: Map }
  // As kept: plain data, with no index entries (they are rebuilt from the records).
  const toPlain = (data) => ({
    name: data.name, version: data.version,
    stores: Array.from(data.stores.values(), (s) => ({
      name: s.name, keyPath: s.keyPath, autoIncrement: s.autoIncrement, current: s.current,
      records: s.records.map((r) => [r.key, r.value]),
      indexes: Array.from(s.indexes.values(), (ix) => ({ name: ix.name, keyPath: ix.keyPath, unique: ix.unique, multiEntry: ix.multiEntry })),
    })),
  });
  const fromPlain = (plain) => {
    const data = { name: plain.name, version: plain.version, stores: new Map() };
    for (const s of plain.stores) {
      const store = makeStore(s.name, s.keyPath, s.autoIncrement);
      store.current = s.current;
      store.records = s.records.map(([key, value]) => ({ key, value }));
      for (const ix of s.indexes) {
        const index = Object.assign({}, ix, { entries: [] });
        for (const r of store.records) { try { addToIndex(index, r.key, r.value); } catch (e) { /* kept as it was */ } }
        store.indexes.set(index.name, index);
      }
      data.stores.set(s.name, store);
    }
    return data;
  };
  const restored = new Set();
  const database = (name) => {
    if (!databases.has(name) && !restored.has(name) && lib.load) {
      restored.add(name);
      let kept = null;
      try { kept = lib.load(name); } catch (e) { /* unreadable: start over */ }
      if (kept) databases.set(name, fromPlain(kept));
    }
    return databases.get(name);
  };
  // Databases changed since they were last handed over (null: deleted).
  const unsaved = new Map();
  let saving = 0;
  const persist = (name, data) => {
    if (!lib.save) return;
    unsaved.set(name, data);
    if (!saving) saving = setTimeout(() => {
      saving = 0;
      for (const [n, d] of unsaved) { try { lib.save(n, d && toPlain(d)); } catch (e) { console.warn("IndexedDB: " + n + " could not be kept: " + e.message); } }
      unsaved.clear();
    }, 1000);
  };

  // ---- requests and transactions -----------------------------------------------------------------
  const later = (fn) => setTimeout(fn, 0);
  class IDBRequest extends EventTarget {
    constructor(source, transaction) { super(); this.source = source; this.transaction = transaction; this.readyState = "pending"; this._result = undefined; this._error = null; }
    get result() { if (this.readyState !== "done") throw new DOMException("The request is not done", "InvalidStateError"); return this._result; }
    get error() { if (this.readyState !== "done") throw new DOMException("The request is not done", "InvalidStateError"); return this._error; }
  }
  handlerProps(IDBRequest.prototype, null, ["success", "error"]);
  class IDBOpenDBRequest extends IDBRequest {}
  handlerProps(IDBOpenDBRequest.prototype, null, ["success", "error", "upgradeneeded", "blocked"]);
  class IDBVersionChangeEvent extends Event {
    constructor(type, init) { super(type, init); this.oldVersion = (init && init.oldVersion) || 0; this.newVersion = init && init.newVersion !== undefined ? init.newVersion : null; }
  }

  class IDBTransaction extends EventTarget {
    constructor(db, names, mode) {
      super();
      this.db = db; this.mode = mode; this.durability = "default"; this.error = null;
      this._names = names; this._queue = []; this._state = "active"; this._copies = new Map(); this._changed = false;
      this._scheduled = false;
      this._schedule();
    }
    get objectStoreNames() { return domStringList(this._names); }
    _store(name) {
      // The store as this transaction sees it: a copy once it writes, so that abort can drop it.
      const live = this.db._data.stores.get(name);
      return this._copies.get(name) || live;
    }
    _writable(name) {
      if (!this._copies.has(name)) this._copies.set(name, copyStore(this.db._data.stores.get(name)));
      this._changed = true;
      return this._copies.get(name);
    }
    objectStore(name) {
      if (this._state === "finished") throw new DOMException("The transaction has finished", "InvalidStateError");
      if (!this._names.includes(name)) throw new DOMException("No object store named '" + name + "' in this transaction", "NotFoundError");
      return new IDBObjectStore(this, name);
    }
    _request(source, op) {
      if (this._state !== "active") throw new DOMException("The transaction is not active", "TransactionInactiveError");
      const request = new IDBRequest(source, this);
      this._queue.push({ request, op });
      this._schedule();
      return request;
    }
    _schedule() {
      if (this._scheduled) return;
      this._scheduled = true;
      later(() => { this._scheduled = false; this._step(); });
    }
    _step() {
      if (this._state !== "active") return;
      const next = this._queue.shift();
      if (!next) { this._commit(); return; }
      const { request, op } = next;
      let failure = null;
      try { request._result = op(); } catch (e) { failure = e; }
      request.readyState = "done";
      if (failure) {
        request._error = failure;
        const event = new Event("error", { bubbles: true, cancelable: true });
        const go = request.dispatchEvent(event);
        if (go && this._state === "active") { this._abort(failure); return; }
      } else {
        request.dispatchEvent(new Event("success"));
      }
      this._schedule();
    }
    _commit() {
      this._state = "finished";
      for (const [name, store] of this._copies) this.db._data.stores.set(name, store);
      if (this._changed) persist(this.db.name, this.db._data);
      this.dispatchEvent(new Event("complete"));
      this.db._finished(this);
    }
    _abort(error) {
      if (this._state === "finished") return;
      this._state = "finished";
      this.error = error || null;
      for (const { request } of this._queue) {
        request.readyState = "done"; request._error = new DOMException("The transaction was aborted", "AbortError");
        request.dispatchEvent(new Event("error", { bubbles: true, cancelable: true }));
      }
      this._queue = [];
      this._copies.clear();
      if (this._onAbort) this._onAbort();
      this.dispatchEvent(new Event("abort", { bubbles: true }));
      this.db._finished(this);
    }
    abort() {
      if (this._state === "finished") throw new DOMException("The transaction has finished", "InvalidStateError");
      later(() => this._abort(null));
      this._state = "aborting";
    }
    commit() { if (this._state === "active" && !this._queue.length) { this._scheduled = true; later(() => this._commit()); } }
  }
  handlerProps(IDBTransaction.prototype, null, ["complete", "abort", "error"]);

  const domStringList = (names) => {
    const list = names.slice().sort();
    list.contains = (n) => list.includes(n);
    list.item = (i) => (i < list.length ? list[i] : null);
    return list;
  };

  class IDBDatabase extends EventTarget {
    constructor(data) { super(); this._data = data; this._closed = false; this._versionChange = null; this._open = new Set(); }
    get name() { return this._data.name; }
    get version() { return this._data.version; }
    get objectStoreNames() { return domStringList(Array.from((this._versionChange ? this._storesNow() : this._data.stores).keys())); }
    _storesNow() { const m = new Map(this._data.stores); for (const [n, s] of this._versionChange._copies) m.set(n, s); for (const n of this._versionChange._deleted || []) m.delete(n); return m; }
    transaction(names, mode) {
      if (this._closed) throw new DOMException("The database is closed", "InvalidStateError");
      if (this._versionChange && this._versionChange._state !== "finished") throw new DOMException("A version change is under way", "InvalidStateError");
      names = typeof names === "string" ? [names] : Array.from(names);
      if (!names.length) throw new DOMException("A transaction needs an object store", "InvalidAccessError");
      for (const n of names) if (!this._data.stores.has(n)) throw new DOMException("No object store named '" + n + "'", "NotFoundError");
      mode = mode || "readonly";
      if (mode !== "readonly" && mode !== "readwrite") throw new TypeError("Unknown transaction mode '" + mode + "'");
      const tx = new IDBTransaction(this, Array.from(new Set(names)), mode);
      this._open.add(tx);
      return tx;
    }
    _finished(tx) { this._open.delete(tx); }
    createObjectStore(name, options) {
      const tx = this._versionChange;
      if (!tx || tx._state !== "active") throw new DOMException("Object stores can only be made while upgrading", "InvalidStateError");
      name = String(name);
      const keyPath = options && options.keyPath !== undefined && options.keyPath !== null ? options.keyPath : null;
      const autoIncrement = !!(options && options.autoIncrement);
      if (keyPath !== null && !validKeyPath(keyPath)) throw new DOMException("Invalid key path", "SyntaxError");
      if (autoIncrement && (keyPath === "" || Array.isArray(keyPath))) throw new DOMException("An auto-increment store cannot have that key path", "InvalidAccessError");
      if (this._storesNow().has(name)) throw new DOMException("An object store named '" + name + "' exists already", "ConstraintError");
      tx._copies.set(name, makeStore(name, Array.isArray(keyPath) ? keyPath.slice() : keyPath, autoIncrement));
      if (tx._deleted) tx._deleted.delete(name);
      tx._names.push(name);
      tx._changed = true;
      return new IDBObjectStore(tx, name);
    }
    deleteObjectStore(name) {
      const tx = this._versionChange;
      if (!tx || tx._state !== "active") throw new DOMException("Object stores can only be removed while upgrading", "InvalidStateError");
      if (!this._storesNow().has(name)) throw new DOMException("No object store named '" + name + "'", "NotFoundError");
      tx._copies.delete(name);
      (tx._deleted || (tx._deleted = new Set())).add(name);
      tx._names = tx._names.filter((n) => n !== name);
      tx._changed = true;
    }
    close() { this._closed = true; openConnections.delete(this); }
  }
  handlerProps(IDBDatabase.prototype, null, ["abort", "close", "error", "versionchange"]);

  class IDBObjectStore {
    constructor(transaction, name) { this.transaction = transaction; this._name = name; }
    get _s() { return this.transaction._store(this._name); }
    get name() { return this._name; }
    get keyPath() { const p = this._s.keyPath; return Array.isArray(p) ? p.slice() : p; }
    get autoIncrement() { return this._s.autoIncrement; }
    get indexNames() { return domStringList(Array.from(this._s.indexes.keys())); }
    _writing() { if (this.transaction.mode === "readonly") throw new DOMException("The transaction is read-only", "ReadOnlyError"); }
    _put(value, key, overwrite) {
      this._writing();
      const s = this._s;
      if (s.keyPath !== null && key !== undefined) throw new DOMException("This store takes its keys from the values", "DataError");
      if (s.keyPath === null && key === undefined && !s.autoIncrement) throw new DOMException("This store needs a key", "DataError");
      value = clone(value);
      let k = key;
      if (s.keyPath !== null) {
        k = evaluate(value, s.keyPath);
        if (k === undefined && !s.autoIncrement) throw new DOMException("The value has no key at its key path", "DataError");
        if (k !== undefined && !validKey(k)) throw dataError(String(k));
      }
      if (k !== undefined) k = ownKey(k);
      return this.transaction._request(this, () => {
        const w = this.transaction._writable(this._name);
        if (k === undefined) {
          if (w.current > 9007199254740992) throw new DOMException("Out of keys", "ConstraintError");
          k = w.current++;
          if (w.keyPath !== null) inject(value, w.keyPath, k);
        } else if (w.autoIncrement && typeof k === "number" && k >= w.current) w.current = Math.floor(k) + 1;
        const at = find(w.records, k);
        const exists = at < w.records.length && cmp(w.records[at].key, k) === 0;
        if (exists && !overwrite) throw new DOMException("A record with that key exists already", "ConstraintError");
        if (exists) removeFromIndexes(w, k);
        try { for (const ix of w.indexes.values()) addToIndex(ix, k, value); } catch (e) { removeFromIndexes(w, k); if (exists) for (const ix of w.indexes.values()) addToIndex(ix, k, w.records[at].value); throw e; }
        if (exists) w.records[at] = { key: k, value }; else w.records.splice(at, 0, { key: k, value });
        return k;
      });
    }
    put(value, key) { return this._put(value, key, true); }
    add(value, key) { return this._put(value, key, false); }
    _first(query) { const r = rangeOf(query); return this._s.records.find((rec) => inRange(r, rec.key)); }
    get(query) { if (query === undefined) throw dataError("undefined"); const r = rangeOf(query); return this.transaction._request(this, () => { const rec = this._s.records.find((x) => inRange(r, x.key)); return rec ? clone(rec.value) : undefined; }); }
    getKey(query) { const r = rangeOf(query); return this.transaction._request(this, () => { const rec = this._s.records.find((x) => inRange(r, x.key)); return rec ? rec.key : undefined; }); }
    getAll(query, count) { const r = rangeOf(query); return this.transaction._request(this, () => limit(this._s.records.filter((x) => inRange(r, x.key)), count).map((x) => clone(x.value))); }
    getAllKeys(query, count) { const r = rangeOf(query); return this.transaction._request(this, () => limit(this._s.records.filter((x) => inRange(r, x.key)), count).map((x) => x.key)); }
    count(query) { const r = rangeOf(query); return this.transaction._request(this, () => this._s.records.filter((x) => inRange(r, x.key)).length); }
    delete(query) {
      this._writing();
      if (query === undefined) throw dataError("undefined");
      const r = rangeOf(query);
      return this.transaction._request(this, () => {
        const w = this.transaction._writable(this._name);
        for (const rec of w.records.filter((x) => inRange(r, x.key))) removeFromIndexes(w, rec.key);
        w.records = w.records.filter((x) => !inRange(r, x.key));
        return undefined;
      });
    }
    clear() {
      this._writing();
      return this.transaction._request(this, () => { const w = this.transaction._writable(this._name); w.records = []; for (const ix of w.indexes.values()) ix.entries = []; return undefined; });
    }
    openCursor(query, direction) { return openCursor(this, rangeOf(query), direction, true, () => this._s.records.map((x) => ({ key: x.key, primaryKey: x.key }))); }
    openKeyCursor(query, direction) { return openCursor(this, rangeOf(query), direction, false, () => this._s.records.map((x) => ({ key: x.key, primaryKey: x.key }))); }
    createIndex(name, keyPath, options) {
      const tx = this.transaction;
      if (!tx.db._versionChange || tx !== tx.db._versionChange) throw new DOMException("Indexes can only be made while upgrading", "InvalidStateError");
      if (!validKeyPath(keyPath)) throw new DOMException("Invalid key path", "SyntaxError");
      const multiEntry = !!(options && options.multiEntry);
      if (multiEntry && Array.isArray(keyPath)) throw new DOMException("A multiEntry index needs a single key path", "InvalidAccessError");
      const w = tx._writable(this._name);
      if (w.indexes.has(name)) throw new DOMException("An index named '" + name + "' exists already", "ConstraintError");
      const ix = { name: String(name), keyPath: Array.isArray(keyPath) ? keyPath.slice() : keyPath, unique: !!(options && options.unique), multiEntry, entries: [] };
      for (const rec of w.records) addToIndex(ix, rec.key, rec.value);
      w.indexes.set(ix.name, ix);
      return new IDBIndex(this, ix.name);
    }
    deleteIndex(name) {
      const tx = this.transaction;
      if (!tx.db._versionChange || tx !== tx.db._versionChange) throw new DOMException("Indexes can only be removed while upgrading", "InvalidStateError");
      const w = tx._writable(this._name);
      if (!w.indexes.delete(name)) throw new DOMException("No index named '" + name + "'", "NotFoundError");
    }
    index(name) {
      if (!this._s.indexes.has(name)) throw new DOMException("No index named '" + name + "'", "NotFoundError");
      return new IDBIndex(this, name);
    }
  }
  const limit = (list, count) => (count === undefined || count === 0 ? list : list.slice(0, count >>> 0));

  class IDBIndex {
    constructor(store, name) { this.objectStore = store; this._name = name; }
    get _ix() { return this.objectStore._s.indexes.get(this._name); }
    get name() { return this._name; }
    get keyPath() { const p = this._ix.keyPath; return Array.isArray(p) ? p.slice() : p; }
    get unique() { return this._ix.unique; }
    get multiEntry() { return this._ix.multiEntry; }
    _matches(query) { const r = rangeOf(query); return this._ix.entries.filter((e) => inRange(r, e.key)); }
    _value(primaryKey) { const s = this.objectStore._s; const rec = s.records[find(s.records, primaryKey)]; return rec ? clone(rec.value) : undefined; }
    get(query) { const tx = this.objectStore.transaction; return tx._request(this, () => { const e = this._matches(query)[0]; return e ? this._value(e.primaryKey) : undefined; }); }
    getKey(query) { const tx = this.objectStore.transaction; return tx._request(this, () => { const e = this._matches(query)[0]; return e ? e.primaryKey : undefined; }); }
    getAll(query, count) { const tx = this.objectStore.transaction; return tx._request(this, () => limit(this._matches(query), count).map((e) => this._value(e.primaryKey))); }
    getAllKeys(query, count) { const tx = this.objectStore.transaction; return tx._request(this, () => limit(this._matches(query), count).map((e) => e.primaryKey)); }
    count(query) { const tx = this.objectStore.transaction; return tx._request(this, () => this._matches(query).length); }
    openCursor(query, direction) { return openCursor(this, rangeOf(query), direction, true, () => this._ix.entries.slice()); }
    openKeyCursor(query, direction) { return openCursor(this, rangeOf(query), direction, false, () => this._ix.entries.slice()); }
  }

  // A cursor walks a snapshot of the keys, looking each value up when it gets there.
  class IDBCursor {
    constructor(source, request, direction, withValue) { this.source = source; this.request = request; this.direction = direction; this._withValue = withValue; this.key = undefined; this.primaryKey = undefined; }
    get _store() { return this.source instanceof IDBIndex ? this.source.objectStore : this.source; }
    continue(key) { this._next((e) => key === undefined || (this.direction.startsWith("next") ? cmp(e.key, key) >= 0 : cmp(e.key, key) <= 0)); }
    continuePrimaryKey(key, primaryKey) { this._next((e) => { const c = cmp(e.key, key); return this.direction.startsWith("next") ? c > 0 || (c === 0 && cmp(e.primaryKey, primaryKey) >= 0) : c < 0 || (c === 0 && cmp(e.primaryKey, primaryKey) <= 0); }); }
    advance(count) { if (!(count > 0)) throw new TypeError("advance() needs a count above zero"); let left = count; this._next(() => --left === 0); }
    update(value) {
      if (!this._withValue) throw new DOMException("A key cursor has no value", "InvalidStateError");
      const store = this._store;
      return store.keyPath === null ? store.put(value, this.primaryKey) : store.put(value);
    }
    delete() { return this._store.delete(this.primaryKey); }
  }
  class IDBCursorWithValue extends IDBCursor {}
  const openCursor = (source, range, direction, withValue, entries) => {
    direction = direction || "next";
    if (!["next", "nextunique", "prev", "prevunique"].includes(direction)) throw new TypeError("Unknown cursor direction '" + direction + "'");
    const tx = source instanceof IDBIndex ? source.objectStore.transaction : source.transaction;
    const request = tx._request(source, () => null);
    const cursor = new (withValue ? IDBCursorWithValue : IDBCursor)(source, request, direction, withValue);
    let list = null, position = -1;
    const advanceTo = (accept) => {
      if (!list) {
        list = entries().filter((e) => inRange(range, e.key));
        if (direction.startsWith("prev")) list.reverse();
        if (direction.endsWith("unique")) list = list.filter((e, i) => i === 0 || cmp(e.key, list[i - 1].key) !== 0);
      }
      for (position++; position < list.length; position++) if (accept(list[position])) break;
      if (position >= list.length) return null;
      const e = list[position];
      cursor.key = e.key; cursor.primaryKey = e.primaryKey;
      if (withValue) {
        const s = cursor._store._s;
        const rec = s.records[find(s.records, e.primaryKey)];
        cursor.value = rec && cmp(rec.key, e.primaryKey) === 0 ? clone(rec.value) : undefined;
      }
      return cursor;
    };
    // The first step is the request itself; each continue() queues the next on the same request.
    tx._queue[tx._queue.length - 1].op = () => advanceTo(() => true);
    cursor._next = (accept) => {
      request.readyState = "pending";
      tx._queue.push({ request, op: () => advanceTo(accept) });
      tx._schedule();
    };
    return request;
  };

  // ---- opening and deleting databases ------------------------------------------------------------
  const openConnections = new Set();
  const factory = {
    open(name, version) {
      name = String(name);
      if (version !== undefined && (!(version >= 1) || version > 9007199254740991)) throw new TypeError("The version must be a positive integer");
      const request = new IDBOpenDBRequest(null, null);
      later(() => {
        let data = database(name);
        const fresh = !data;
        if (!data) data = { name, version: 0, stores: new Map() };
        const wanted = version === undefined ? Math.max(data.version, 1) : Math.floor(version);
        if (wanted < data.version) {
          request.readyState = "done"; request._error = new DOMException("The database is already at version " + data.version, "VersionError");
          request.dispatchEvent(new Event("error", { bubbles: true, cancelable: true }));
          return;
        }
        const db = new IDBDatabase(data);
        const succeed = () => {
          openConnections.add(db);
          request.readyState = "done"; request._result = db; request.transaction = null;
          request.dispatchEvent(new Event("success"));
        };
        if (wanted === data.version) { succeed(); return; }
        // Others connected to it hear that it is about to change.
        for (const other of openConnections) {
          if (other.name === name && other !== db) other.dispatchEvent(new IDBVersionChangeEvent("versionchange", { oldVersion: data.version, newVersion: wanted }));
        }
        const oldVersion = data.version;
        if (fresh) databases.set(name, data);
        const tx = new IDBTransaction(db, Array.from(data.stores.keys()), "versionchange");
        db._versionChange = tx;
        data.version = wanted;
        tx._changed = true;
        const commit = tx._commit.bind(tx);
        tx._commit = () => {
          for (const n of tx._deleted || []) data.stores.delete(n);
          commit();
          db._versionChange = null;
          succeed();
        };
        tx._onAbort = () => {
          data.version = oldVersion;
          if (fresh) databases.delete(name);
          db._versionChange = null;
          request.readyState = "done"; request._result = undefined; request._error = new DOMException("The upgrade was aborted", "AbortError");
          request.dispatchEvent(new Event("error", { bubbles: true, cancelable: true }));
        };
        request.readyState = "done"; request._result = db; request.transaction = tx;
        request.dispatchEvent(new IDBVersionChangeEvent("upgradeneeded", { oldVersion, newVersion: wanted }));
      });
      return request;
    },
    deleteDatabase(name) {
      name = String(name);
      const request = new IDBOpenDBRequest(null, null);
      later(() => {
        const data = database(name);
        for (const other of openConnections) if (other.name === name) { other.dispatchEvent(new IDBVersionChangeEvent("versionchange", { oldVersion: data ? data.version : 0, newVersion: null })); }
        databases.delete(name);
        restored.add(name);
        persist(name, null);
        request.readyState = "done"; request._result = undefined;
        request.dispatchEvent(new IDBVersionChangeEvent("success", { oldVersion: data ? data.version : 0, newVersion: null }));
      });
      return request;
    },
    databases() {
      const names = new Set(databases.keys());
      if (lib.names) for (const n of lib.names()) names.add(n);
      return Promise.resolve(Array.from(names).map((n) => database(n)).filter(Boolean).map((d) => ({ name: d.name, version: d.version })));
    },
    cmp(a, b) { if (!validKey(a) || !validKey(b)) throw dataError(String(validKey(a) ? b : a)); return cmp(a, b); },
  };
  class IDBFactory {}
  Object.setPrototypeOf(factory, IDBFactory.prototype);

  define(global, {
    indexedDB: factory, IDBFactory, IDBDatabase, IDBTransaction, IDBObjectStore, IDBIndex, IDBCursor, IDBCursorWithValue,
    IDBKeyRange, IDBRequest, IDBOpenDBRequest, IDBVersionChangeEvent,
  });
})(globalThis, globalThis.__idbLib);
