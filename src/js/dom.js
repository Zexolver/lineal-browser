// What pages expect to find, written once for every JavaScript engine.
//
// The engine gives this file one native function, `__host(op, ...args)`, which passes numbers,
// strings and booleans to Rust and back (lists come packed into strings). `__OPS` (prepended by
// Rust) names the calls. Page nodes live in Rust; here each is a small wrapper around its id.
(function (global) {
  "use strict";
  const rawHost = global.__host, OP = global.__OPS;
  const inWorker = rawHost(OP.IN_WORKER);
  // Engines that can lend Rust's bytes to scripts as an ArrayBuffer (WebAssembly memories).
  const hostBuffer = global.__hostBuffer, hostDetach = global.__hostDetach;
  delete global.__hostBuffer;
  delete global.__hostDetach;
  delete global.__host;
  delete global.__OPS;
  // Calls that change the page mark its layout as possibly different (for ResizeObserver).
  let layoutChanged = false;
  const CHANGES = new Set([OP.INSERT, OP.REMOVE, OP.SET_ATTR, OP.REMOVE_ATTR, OP.SET_DATA, OP.SET_TEXT_CONTENT, OP.SET_INNER_HTML, OP.SET_VALUE]);
  const host = (op, a, b, c, d, e, f, g) => {
    if (CHANGES.has(op)) layoutChanged = true;
    return rawHost(op, a, b, c, d, e, f, g);
  };

  const define = (obj, props) => {
    for (const k of Object.keys(props)) {
      Object.defineProperty(obj, k, { value: props[k], writable: true, configurable: true, enumerable: false });
    }
  };
  const ids = (packed) => (packed ? packed.split(",").map(Number) : []);

  // ---- console ------------------------------------------------------------------------------
  const show = (v, depth) => {
    if (typeof v === "string") return depth ? JSON.stringify(v) : v;
    if (v === null || v === undefined || typeof v !== "object") {
      if (typeof v === "function") return "function " + (v.name || "") + "()";
      if (typeof v === "symbol") return v.toString();
      if (typeof v === "bigint") return v + "n";
      return String(v);
    }
    if (v instanceof Error) {
      // As a browser's console does, an error that is logged says where it came from.
      const frames = depth === 0 && typeof v.stack === "string" ? v.stack.split("\n").map((l) => l.trim()).filter((l) => l.startsWith("at ")).slice(0, 5) : [];
      return (v.name || "Error") + ": " + v.message + frames.map((f) => "\n    " + f).join("");
    }
    if (v && v[ID] !== undefined) return v.nodeType === 1 ? "<" + v.localName + ">" : v.nodeName;
    if (depth > 2) return Array.isArray(v) ? "[…]" : "{…}";
    try {
      if (Array.isArray(v)) return depth ? "[" + v.map((x) => show(x, depth + 1)).join(", ") + "]" : String(v);
      const keys = Object.keys(v).slice(0, 30);
      return "{" + keys.map((k) => k + ": " + show(v[k], depth + 1)).join(", ") + "}";
    } catch (e) {
      return Object.prototype.toString.call(v);
    }
  };
  const ID = Symbol("id");
  const log = (level) => (...args) => {
    host(OP.CONSOLE, level, args.map((a) => show(a, 0)).join(" "));
  };
  const console = {};
  for (const level of ["log", "info", "warn", "error", "debug"]) console[level] = log(level);
  console.trace = log("debug");
  console.assert = (ok, ...rest) => { if (!ok) console.error("Assertion failed:", ...rest); };
  for (const quiet of ["group", "groupCollapsed", "groupEnd", "time", "timeEnd", "timeLog", "table", "dir", "count", "clear"]) {
    console[quiet] = quiet === "table" || quiet === "dir" ? log("log") : () => {};
  }
  define(global, { console });

  // ---- errors that must not escape into Rust ------------------------------------------------
  const report = (error) => {
    try {
      let text = error instanceof Error ? (error.name || "Error") + ": " + error.message : show(error, 0);
      // Where it happened: the first frame of the stack that names a place.
      const frame = error instanceof Error && typeof error.stack === "string" ? /\bat [^\n]*?\(?([^\s()]+:\d+:\d+)\)?/.exec(error.stack) : null;
      if (frame) text += " (" + frame[1].replace(/^.*\//, "") + ")";
      let handled = false;
      if (typeof global.onerror === "function") handled = global.onerror(text, "", 0, 0, error) === true;
      // What nobody in a worker handles is its page's to hear of.
      if (!handled) inWorker ? host(OP.WORKER_FAIL, text) : host(OP.CONSOLE, "error", "Uncaught " + text);
    } catch (e) { /* reporting must never throw */ }
  };
  const guarded = (fn, self, args) => {
    try { return fn.apply(self, args); } catch (e) { report(e); }
  };

  // ---- DOMException -------------------------------------------------------------------------
  class DOMException extends Error {
    constructor(message, name) { super(message); this.name = name || "Error"; }
  }

  // ---- events -------------------------------------------------------------------------------
  const LISTENERS = Symbol("listeners");
  // Event types some listener was ever added for: lets frequent events nobody wants be skipped.
  const heard = new Set();
  class Event {
    constructor(type, init) {
      init = init || {};
      this.type = String(type);
      this.bubbles = !!init.bubbles;
      this.cancelable = !!init.cancelable;
      this.composed = !!init.composed;
      this.target = null;
      this.currentTarget = null;
      this.eventPhase = 0;
      this.defaultPrevented = false;
      this.isTrusted = false;
      this.timeStamp = host(OP.NOW);
      this._stop = false;
      this._stopNow = false;
    }
    preventDefault() { if (this.cancelable) this.defaultPrevented = true; }
    stopPropagation() { this._stop = true; }
    stopImmediatePropagation() { this._stop = this._stopNow = true; }
    composedPath() { return this._path ? this._path.slice() : []; }
    get srcElement() { return this.target; }
    get returnValue() { return !this.defaultPrevented; }
    set returnValue(v) { if (v === false) this.preventDefault(); }
    get cancelBubble() { return this._stop; }
    set cancelBubble(v) { if (v) this._stop = true; }
    initEvent(type, bubbles, cancelable) { this.type = type; this.bubbles = !!bubbles; this.cancelable = !!cancelable; }
  }
  Event.NONE = 0; Event.CAPTURING_PHASE = 1; Event.AT_TARGET = 2; Event.BUBBLING_PHASE = 3;
  class CustomEvent extends Event {
    constructor(type, init) { super(type, init); this.detail = init && init.detail !== undefined ? init.detail : null; }
  }
  class UIEvent extends Event {
    constructor(type, init) { super(type, init); this.detail = (init && init.detail) || 0; this.view = global; }
  }
  const withKeys = (ev, init) => {
    for (const k of ["altKey", "ctrlKey", "metaKey", "shiftKey"]) ev[k] = !!(init && init[k]);
  };
  class MouseEvent extends UIEvent {
    constructor(type, init) {
      super(type, init); init = init || {}; withKeys(this, init);
      this.button = init.button || 0; this.buttons = init.buttons || 0;
      this.clientX = init.clientX || 0; this.clientY = init.clientY || 0;
      this.pageX = this.clientX; this.pageY = this.clientY; this.screenX = this.clientX; this.screenY = this.clientY;
      this.relatedTarget = init.relatedTarget || null;
    }
  }
  class PointerEvent extends MouseEvent {
    constructor(type, init) { super(type, init); this.pointerId = 1; this.pointerType = "mouse"; this.isPrimary = true; }
  }
  class KeyboardEvent extends UIEvent {
    constructor(type, init) {
      super(type, init); init = init || {}; withKeys(this, init);
      this.key = init.key || ""; this.code = init.code || ""; this.repeat = !!init.repeat;
      this.keyCode = init.keyCode || 0; this.which = this.keyCode; this.isComposing = false;
    }
  }
  class InputEvent extends UIEvent {
    constructor(type, init) {
      super(type, init); init = init || {};
      this.data = init.data === undefined ? null : init.data; this.inputType = init.inputType || ""; this.isComposing = !!init.isComposing;
      this.dataTransfer = init.dataTransfer || null; this._ranges = init.targetRanges || [];
    }
    getTargetRanges() { return this._ranges.slice(); }
  }
  class FocusEvent extends UIEvent {
    constructor(type, init) { super(type, init); this.relatedTarget = (init && init.relatedTarget) || null; }
  }
  class ErrorEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.message = init.message || ""; this.error = init.error || null; }
  }
  class PromiseRejectionEvent extends Event {
    constructor(type, init) { super(type, init); this.promise = init && init.promise; this.reason = init && init.reason; }
  }
  class SubmitEvent extends Event {
    constructor(type, init) { super(type, init); this.submitter = (init && init.submitter) || null; }
  }
  class PopStateEvent extends Event { constructor(type, init) { super(type, init); this.state = init && init.state; } }
  class HashChangeEvent extends Event {
    constructor(type, init) { super(type, init); this.oldURL = (init && init.oldURL) || ""; this.newURL = (init && init.newURL) || ""; }
  }
  class TransitionEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.propertyName = init.propertyName || ""; this.elapsedTime = init.elapsedTime || 0; this.pseudoElement = init.pseudoElement || ""; }
  }
  class AnimationEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.animationName = init.animationName || ""; this.elapsedTime = init.elapsedTime || 0; this.pseudoElement = init.pseudoElement || ""; }
  }
  class CloseEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.code = init.code || 0; this.reason = init.reason || ""; this.wasClean = !!init.wasClean; }
  }
  class MessageEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.data = init.data; this.origin = init.origin || ""; this.lastEventId = init.lastEventId || ""; this.ports = init.ports || []; this.source = init.source || null; }
  }
  class ProgressEvent extends Event {
    constructor(type, init) { super(type, init); init = init || {}; this.lengthComputable = !!init.lengthComputable; this.loaded = Number(init.loaded) || 0; this.total = Number(init.total) || 0; }
  }

  // Called without a receiver (a bare `addEventListener(...)` in strict code), these act on the
  // global object, as the methods of a browser's global do.
  const receiver = (self) => (self === undefined || self === null ? global : self);
  class EventTarget {
    addEventListener(type, callback, options) {
      if (!callback) return;
      const target = receiver(this);
      const capture = typeof options === "boolean" ? options : !!(options && options.capture);
      const once = !!(options && options.once), signal = options && options.signal;
      if (signal && signal.aborted) return;
      heard.add(type);
      const map = target[LISTENERS] || (target[LISTENERS] = new Map());
      let list = map.get(type);
      if (!list) map.set(type, (list = []));
      if (list.some((l) => l.callback === callback && l.capture === capture)) return;
      const entry = { callback, capture, once };
      list.push(entry);
      if (signal) signal.addEventListener("abort", () => target.removeEventListener(type, callback, capture), { once: true });
    }
    removeEventListener(type, callback, options) {
      const capture = typeof options === "boolean" ? options : !!(options && options.capture);
      const target = receiver(this);
      const list = target[LISTENERS] && target[LISTENERS].get(type);
      if (!list) return;
      const i = list.findIndex((l) => l.callback === callback && l.capture === capture);
      if (i >= 0) list.splice(i, 1);
    }
    dispatchEvent(event) {
      if (!(event instanceof Event)) throw new TypeError("dispatchEvent needs an Event");
      // target, then its ancestors, then the document's window
      const target = receiver(this);
      const path = [target];
      if (target[ID] !== undefined) {
        for (let n = target.parentNode; n; n = n.parentNode) path.push(n);
        if (path[path.length - 1] === document) path.push(global);
      }
      event.target = target; event._path = path; event._stop = event._stopNow = false;
      const run = (node, phase) => {
        event.currentTarget = node; event.eventPhase = phase;
        const list = node[LISTENERS] && node[LISTENERS].get(event.type);
        const handler = phase !== 1 ? inlineHandler(node, event.type) : null;
        if (handler) {
          try { if (handler.call(node, event) === false) event.preventDefault(); } catch (e) { report(e); }
        }
        if (!list) return;
        for (const l of list.slice()) {
          if (event._stopNow) break;
          if (phase === 1 ? !l.capture : phase === 3 && l.capture) continue;
          if (l.once) target.removeEventListener.call(node, event.type, l.callback, l.capture);
          const cb = l.callback;
          try { typeof cb === "function" ? cb.call(node, event) : cb.handleEvent(event); } catch (e) { report(e); }
        }
      };
      for (let i = path.length - 1; i > 0 && !event._stop; i--) run(path[i], 1);
      if (!event._stop) run(target, 2);
      if (event.bubbles) for (let i = 1; i < path.length && !event._stop; i++) run(path[i], 3);
      event.currentTarget = null; event.eventPhase = 0;
      return !event.defaultPrevented;
    }
  }
  // `el.onclick = fn` and `<button onclick="...">`.
  const HANDLERS = Symbol("handlers");
  const inlineHandler = (node, type) => {
    const set = node[HANDLERS];
    if (set && set[type] !== undefined) return set[type];
    if (node[ID] !== undefined && node.nodeType === 1) {
      const code = host(OP.GET_ATTR, node[ID], "on" + type);
      if (code !== null) {
        let fn = null;
        try { fn = new Function("event", code); } catch (e) { report(e); }
        (node[HANDLERS] || (node[HANDLERS] = {}))[type] = fn;
        return fn;
      }
    }
    return null;
  };
  const EVENT_NAMES = ["abort", "blur", "change", "click", "close", "contextmenu", "dblclick", "error", "focus", "focusin", "focusout",
    "input", "invalid", "keydown", "keypress", "keyup", "load", "mousedown", "mouseenter", "mouseleave", "mousemove", "mouseout",
    "mouseover", "mouseup", "pointerdown", "pointerup", "pointermove", "reset", "resize", "scroll", "select", "submit", "toggle",
    "touchstart", "touchend", "touchmove", "transitionend", "animationend", "wheel", "beforeunload", "unload", "hashchange",
    "popstate", "message", "online", "offline", "pagehide", "pageshow", "storage", "visibilitychange", "readystatechange",
    "DOMContentLoaded", "unhandledrejection", "rejectionhandled", "languagechange"];
  const handlerProps = (proto, skip, only) => {
    for (const name of only || EVENT_NAMES) {
      if (skip && skip.includes(name)) continue;
      Object.defineProperty(proto, "on" + name.toLowerCase(), {
        configurable: true, enumerable: true,
        get() { return inlineHandler(this, name); },
        set(fn) { heard.add(name); (this[HANDLERS] || (this[HANDLERS] = {}))[name] = typeof fn === "function" ? fn : null; },
      });
    }
  };

  // ---- abort --------------------------------------------------------------------------------
  class AbortSignal extends EventTarget {
    constructor() { super(); this.aborted = false; this.reason = undefined; }
    throwIfAborted() { if (this.aborted) throw this.reason; }
    static abort(reason) { const s = new AbortSignal(); s.aborted = true; s.reason = reason === undefined ? new DOMException("Aborted", "AbortError") : reason; return s; }
    static timeout(ms) { const c = new AbortController(); setTimeout(() => c.abort(new DOMException("Timed out", "TimeoutError")), ms); return c.signal; }
    static any(signals) {
      const c = new AbortController();
      for (const s of signals) { if (s.aborted) { c.abort(s.reason); break; } s.addEventListener("abort", () => c.abort(s.reason), { once: true }); }
      return c.signal;
    }
  }
  handlerProps(AbortSignal.prototype, EVENT_NAMES.filter((n) => n !== "abort"));
  class AbortController {
    constructor() { this.signal = new AbortSignal(); }
    abort(reason) {
      const s = this.signal;
      if (s.aborted) return;
      s.aborted = true; s.reason = reason === undefined ? new DOMException("Aborted", "AbortError") : reason;
      s.dispatchEvent(new Event("abort"));
    }
  }

  // ---- mutation observers --------------------------------------------------------------------
  const observers = new Set();
  let delivering = false;
  const record = (type, target, extra) => {
    if (!observers.size) return;
    let hit = false;
    for (const ob of observers) {
      for (const reg of ob._regs) {
        const opts = reg.options;
        if (type === "childList" ? !opts.childList : type === "attributes" ? !opts.attributes : !opts.characterData) continue;
        if (reg.node !== target && !(opts.subtree && reg.node.contains(target))) continue;
        if (type === "attributes" && opts.attributeFilter && !opts.attributeFilter.includes(extra.attributeName)) continue;
        // The node lists are NodeLists (code walks them with `item()`).
        const nodes = (a) => { const l = new NodeList(); if (a) for (const n of a) l.push(n); return l; };
        ob._queue.push(Object.assign({
          type, target, previousSibling: null, nextSibling: null,
          attributeName: null, attributeNamespace: null, oldValue: null,
        }, extra, { addedNodes: nodes(extra.addedNodes), removedNodes: nodes(extra.removedNodes) }));
        hit = true;
        break;
      }
    }
    if (hit && !delivering) {
      delivering = true;
      queueMicrotask(() => {
        delivering = false;
        for (const ob of Array.from(observers)) {
          if (!ob._queue.length) continue;
          const records = ob._queue; ob._queue = [];
          guarded(ob._callback, ob, [records, ob]);
        }
      });
    }
  };
  class MutationObserver {
    constructor(callback) { this._callback = callback; this._regs = []; this._queue = []; }
    observe(node, options) {
      options = Object.assign({}, options);
      if (options.attributeFilter || options.attributeOldValue) options.attributes = options.attributes !== false;
      if (options.characterDataOldValue) options.characterData = options.characterData !== false;
      const existing = this._regs.find((r) => r.node === node);
      if (existing) existing.options = options; else this._regs.push({ node, options });
      observers.add(this);
    }
    disconnect() { this._regs = []; this._queue = []; observers.delete(this); }
    takeRecords() { const r = this._queue; this._queue = []; return r; }
  }

  // ---- nodes --------------------------------------------------------------------------------
  const nodes = new Map(); // id -> wrapper
  const NS = { h: "http://www.w3.org/1999/xhtml", s: "http://www.w3.org/2000/svg", m: "http://www.w3.org/1998/Math/MathML" };
  const NS_KEY = { "http://www.w3.org/2000/svg": "s", "http://www.w3.org/1998/Math/MathML": "m" };
  const wrap = (id) => {
    if (id === null || id === undefined) return null;
    let node = nodes.get(id);
    if (node) return node;
    const info = host(OP.NODE_INFO, id);
    if (info === null) return null;
    const type = info.charCodeAt(0) - 48;
    if (type === 1) {
      const ns = info[2], name = info.slice(4);
      const custom = name.includes("-") ? registry.get(name) : null;
      node = Object.create(custom ? HTMLElement.prototype : elementClass(name, ns).prototype);
      node[ID] = id; node._name = name; node._ns = ns;
      nodes.set(id, node);
      if (custom) upgrade(node, custom);
      return node;
    }
    node = Object.create(type === 3 ? Text.prototype : type === 8 ? Comment.prototype : type === 9 ? Document.prototype : Node.prototype);
    node[ID] = id;
    nodes.set(id, node);
    return node;
  };
  const idOf = (node) => {
    if (!node || node[ID] === undefined) throw new TypeError("not a Node");
    return node[ID];
  };
  class NodeList extends Array {
    item(i) { return this[i] === undefined ? null : this[i]; }
    static get [Symbol.species]() { return Array; }
  }
  class HTMLCollection extends NodeList {
    namedItem(name) { return this.find((e) => e.id === name || e.getAttribute("name") === name) || null; }
  }
  const list = (packed, Cls) => {
    const out = new (Cls || NodeList)();
    for (const id of ids(packed)) out.push(wrap(id));
    return out;
  };
  // The element children of a node, as a collection.
  const elementsOf = (node) => {
    const out = new HTMLCollection();
    for (const id of ids(host(OP.CHILDREN, node[ID]))) { const n = wrap(id); if (n.nodeType === 1) out.push(n); }
    return out;
  };
  // Turns `append(...)`-style arguments into one node (strings become text).
  const toNode = (items) => {
    if (items.length === 1) return typeof items[0] === "string" || items[0] === null || typeof items[0] !== "object" ? document.createTextNode(String(items[0])) : items[0];
    const frag = document.createDocumentFragment();
    for (const item of items) frag.appendChild(item !== null && typeof item === "object" ? item : document.createTextNode(String(item)));
    return frag;
  };
  const connected = (node) => {
    for (let n = node; n; n = n.parentNode) if (n === document) return true;
    return false;
  };
  // Custom element reactions for a subtree that just entered or left the document.
  const lifecycle = (node, name) => {
    if (!registry.size || node.nodeType !== 1) return;
    const visit = (el) => {
      if (el._custom && typeof el[name] === "function") guarded(el[name], el, []);
      for (const c of el.children) visit(c);
    };
    visit(node);
  };
  const insert = (parent, node, ref) => {
    const pid = idOf(parent);
    if (node.nodeType === 11) {
      const kids = Array.from(node.childNodes);
      for (const k of kids) insert(parent, k, ref);
      return node;
    }
    idOf(node);
    for (let n = parent; n; n = n.parentNode) if (n === node) throw new DOMException("The new child contains the parent", "HierarchyRequestError");
    if (ref && ref.parentNode !== parent) throw new DOMException("The reference node is not a child of this node", "NotFoundError");
    const old = node.parentNode, wasConnected = old && connected(node);
    if (old) record("childList", old, { removedNodes: [node], previousSibling: node.previousSibling, nextSibling: node.nextSibling });
    host(OP.INSERT, pid, node[ID], ref ? ref[ID] : null);
    record("childList", parent, { addedNodes: [node], previousSibling: node.previousSibling, nextSibling: node.nextSibling });
    if (registry.size) {
      const now = connected(node);
      if (wasConnected && !now) lifecycle(node, "disconnectedCallback");
      if (now) { if (wasConnected) lifecycle(node, "disconnectedCallback"); upgradeTree(node); lifecycle(node, "connectedCallback"); }
    }
    if (freshScripts && node.nodeType === 1) runFreshScripts(node);
    if (node.nodeType === 1 && LOADS.test(node._name) || (node.nodeType === 1 && node._hasLoads)) announceLoads(node);
    return node;
  };
  // Stylesheets, preloads and images that scripts add to the page report `load`, because code
  // (bundler runtimes, React) waits for exactly that before going on. Lineal applies stylesheets
  // itself and doesn't draw images, so "loaded" is said once the element is in the page.
  const LOADS = /^(link|img)$/;
  const announceLoads = (root) => {
    const found = LOADS.test(root._name) ? [root] : Array.from(root.querySelectorAll("link[href], img[src]"));
    for (const el of found) {
      if (el._announced || !connected(el)) continue;
      const address = el.getAttribute(el._name === "link" ? "href" : "src");
      if (!address) continue;
      el._announced = true;
      setTimeout(() => { if (connected(el)) el.dispatchEvent(new Event("load")); }, 0);
    }
  };
  // Scripts made with createElement run when they join the document (parsed ones are Rust's job,
  // and ones that came from innerHTML never run).
  let freshScripts = 0;
  const CLASSIC = /^(|text\/javascript|application\/javascript|application\/x-javascript|text\/ecmascript|application\/ecmascript)$/i;
  const runFreshScripts = (root) => {
    const found = root._name === "script" ? [root] : Array.from(root.querySelectorAll("script"));
    for (const el of found) {
      if (!el._fresh || !connected(el)) continue;
      el._fresh = false; freshScripts--;
      if (!CLASSIC.test((el.getAttribute("type") || "").trim())) continue;
      if (el.hasAttribute("src")) { host(OP.RUN_SCRIPT, el[ID]); continue; }
      const code = el.textContent, before = internal.currentScript;
      internal.currentScript = el;
      try { (0, eval)(code); } catch (e) { report(e); } finally { internal.currentScript = before; }
    }
  };
  const detach = (node) => {
    const parent = node.parentNode;
    if (!parent) return;
    const was = registry.size && connected(node);
    record("childList", parent, { removedNodes: [node], previousSibling: node.previousSibling, nextSibling: node.nextSibling });
    host(OP.REMOVE, node[ID]);
    if (was) lifecycle(node, "disconnectedCallback");
  };

  class Node extends EventTarget {
    get nodeType() { return this._fragment ? 11 : 1; }
    get nodeName() { return "#node"; }
    get nodeValue() { return null; }
    set nodeValue(v) {}
    get ownerDocument() { return this === document ? null : document; }
    get parentNode() { return this._fragment || this[ID] === undefined ? null : unfragment(wrap(host(OP.PARENT, this[ID]))); }
    get parentElement() { const p = this.parentNode; return p && p.nodeType === 1 ? p : null; }
    get childNodes() { return list(host(OP.CHILDREN, this[ID])); }
    get firstChild() { return wrap(host(OP.FIRST_CHILD, this[ID])); }
    get lastChild() { return wrap(host(OP.LAST_CHILD, this[ID])); }
    get nextSibling() { return wrap(host(OP.NEXT_SIBLING, this[ID])); }
    get previousSibling() { return wrap(host(OP.PREV_SIBLING, this[ID])); }
    get isConnected() { return connected(this); }
    get baseURI() { return host(OP.LOCATION); }
    get textContent() { return this.nodeType === 9 ? null : host(OP.TEXT_CONTENT, this[ID]); }
    set textContent(v) {
      if (this.nodeType === 9) return;
      const removed = Array.from(this.childNodes);
      if (registry.size && connected(this)) for (const r of removed) lifecycle(r, "disconnectedCallback");
      host(OP.SET_TEXT_CONTENT, this[ID], v === null || v === undefined ? "" : String(v));
      record("childList", this, { removedNodes: removed, addedNodes: Array.from(this.childNodes) });
    }
    hasChildNodes() { return host(OP.FIRST_CHILD, this[ID]) !== null; }
    appendChild(node) { return insert(this, node, null); }
    insertBefore(node, ref) { return insert(this, node, ref || null); }
    removeChild(node) {
      if (!node || node.parentNode !== this) throw new DOMException("The node to be removed is not a child of this node", "NotFoundError");
      detach(node);
      return node;
    }
    replaceChild(node, old) {
      if (!old || old.parentNode !== this) throw new DOMException("The node to be replaced is not a child of this node", "NotFoundError");
      if (node === old) return old;
      insert(this, node, old);
      detach(old);
      return old;
    }
    cloneNode(deep) {
      const copy = wrap(host(OP.CLONE, this[ID], !!deep));
      if (registry.size) upgradeTree(copy);
      return copy;
    }
    contains(other) {
      for (let n = other; n; n = n.parentNode) if (n === this) return true;
      return false;
    }
    getRootNode() { let n = this; while (n.parentNode) n = n.parentNode; return n; }
    isSameNode(other) { return other === this; }
    isEqualNode(other) { return !!other && (other === this || (other.nodeType === this.nodeType && other.nodeName === this.nodeName && (this.nodeType === 1 ? other.outerHTML === this.outerHTML : other.nodeValue === this.nodeValue))); }
    compareDocumentPosition(other) {
      if (other === this) return 0;
      if (this.contains(other)) return 20;
      if (other.contains && other.contains(this)) return 10;
      const order = (n) => { const path = []; for (; n; n = n.parentNode) path.unshift(n); return path; };
      const a = order(this), b = order(other);
      if (a[0] !== b[0]) return 1;
      let i = 0;
      while (a[i] === b[i]) i++;
      const kids = Array.from(a[i - 1].childNodes);
      return kids.indexOf(a[i]) < kids.indexOf(b[i]) ? 4 : 2;
    }
    normalize() {}
    lookupNamespaceURI() { return null; }
  }
  for (const [k, v] of Object.entries({ ELEMENT_NODE: 1, TEXT_NODE: 3, COMMENT_NODE: 8, DOCUMENT_NODE: 9, DOCUMENT_TYPE_NODE: 10, DOCUMENT_FRAGMENT_NODE: 11,
    DOCUMENT_POSITION_DISCONNECTED: 1, DOCUMENT_POSITION_PRECEDING: 2, DOCUMENT_POSITION_FOLLOWING: 4, DOCUMENT_POSITION_CONTAINS: 8, DOCUMENT_POSITION_CONTAINED_BY: 16 })) {
    Node[k] = v; Node.prototype[k] = v;
  }
  // Shared by elements, text and comments.
  const childNode = {
    remove() { detach(this); },
    before(...items) { const p = this.parentNode; if (p) insert(p, toNode(items), this); },
    after(...items) { const p = this.parentNode; if (p) insert(p, toNode(items), this.nextSibling); },
    replaceWith(...items) { const p = this.parentNode; if (!p) return; const next = this.nextSibling; detach(this); insert(p, toNode(items), next); },
  };
  const siblingElements = {
    nextElementSibling: { get() { let n = this.nextSibling; while (n && n.nodeType !== 1) n = n.nextSibling; return n; } },
    previousElementSibling: { get() { let n = this.previousSibling; while (n && n.nodeType !== 1) n = n.previousSibling; return n; } },
  };

  class CharacterData extends Node {
    get data() { return host(OP.GET_DATA, this[ID]); }
    set data(v) {
      const old = this.data;
      host(OP.SET_DATA, this[ID], v === null ? "" : String(v));
      record("characterData", this, { oldValue: old });
    }
    get nodeValue() { return this.data; }
    set nodeValue(v) { this.data = v; }
    get textContent() { return this.data; }
    set textContent(v) { this.data = v; }
    get length() { return this.data.length; }
    appendData(s) { this.data += s; }
    deleteData(o, c) { const d = this.data; this.data = d.slice(0, o) + d.slice(o + c); }
    insertData(o, s) { const d = this.data; this.data = d.slice(0, o) + s + d.slice(o); }
    replaceData(o, c, s) { const d = this.data; this.data = d.slice(0, o) + s + d.slice(o + c); }
    substringData(o, c) { return this.data.substr(o, c); }
  }
  define(CharacterData.prototype, childNode);
  Object.defineProperties(CharacterData.prototype, siblingElements);
  class Text extends CharacterData {
    constructor(data) { super(); return document.createTextNode(data === undefined ? "" : data); }
    get nodeType() { return 3; }
    get nodeName() { return "#text"; }
    get wholeText() { return this.data; }
    splitText(offset) {
      const d = this.data, rest = document.createTextNode(d.slice(offset));
      this.data = d.slice(0, offset);
      if (this.parentNode) insert(this.parentNode, rest, this.nextSibling);
      return rest;
    }
  }
  class Comment extends CharacterData {
    constructor(data) { super(); return document.createComment(data === undefined ? "" : data); }
    get nodeType() { return 8; }
    get nodeName() { return "#comment"; }
  }

  // ---- token lists, datasets, inline styles -------------------------------------------------
  class DOMTokenList {
    constructor(el, attr) { this._el = el; this._attr = attr; }
    _get() { const v = this._el.getAttribute(this._attr); return v ? v.split(/[\t\n\f\r ]+/).filter(Boolean) : []; }
    _set(tokens) { this._el.setAttribute(this._attr, tokens.join(" ")); }
    get length() { return this._get().length; }
    get value() { return this._el.getAttribute(this._attr) || ""; }
    set value(v) { this._el.setAttribute(this._attr, v); }
    item(i) { const t = this._get()[i]; return t === undefined ? null : t; }
    contains(t) { return this._get().includes(t); }
    add(...ts) { const cur = this._get(); for (const t of ts) if (!cur.includes(t)) cur.push(t); this._set(cur); }
    remove(...ts) { this._set(this._get().filter((t) => !ts.includes(t))); }
    toggle(t, force) {
      const has = this.contains(t), want = force === undefined ? !has : !!force;
      if (want !== has) want ? this.add(t) : this.remove(t);
      return want;
    }
    replace(a, b) { const cur = this._get(), i = cur.indexOf(a); if (i < 0) return false; cur[i] = b; this._set(cur); return true; }
    supports() { return true; }
    forEach(f, self) { this._get().forEach((t, i) => f.call(self, t, i, this)); }
    entries() { return this._get().entries(); }
    keys() { return this._get().keys(); }
    values() { return this._get().values(); }
    [Symbol.iterator]() { return this._get()[Symbol.iterator](); }
    toString() { return this.value; }
  }
  const kebab = (s) => s.replace(/[A-Z]/g, (c) => "-" + c.toLowerCase());
  const camel = (s) => s.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
  const dataset = (el) => new Proxy({}, {
    get(_, k) { if (typeof k !== "string") return undefined; const v = el.getAttribute("data-" + kebab(k)); return v === null ? undefined : v; },
    set(_, k, v) { el.setAttribute("data-" + kebab(k), String(v)); return true; },
    has(_, k) { return typeof k === "string" && el.hasAttribute("data-" + kebab(k)); },
    deleteProperty(_, k) { el.removeAttribute("data-" + kebab(k)); return true; },
    ownKeys() { return el.getAttributeNames().filter((n) => n.startsWith("data-")).map((n) => camel(n.slice(5))); },
    getOwnPropertyDescriptor(_, k) { const v = el.getAttribute("data-" + kebab(String(k))); return v === null ? undefined : { value: v, writable: true, enumerable: true, configurable: true }; },
  });
  // An element's `style`: a view of its `style` attribute.
  const parseStyle = (text) => {
    const out = new Map();
    for (const part of (text || "").split(";")) {
      const i = part.indexOf(":");
      if (i < 0) continue;
      const name = part.slice(0, i).trim(), value = part.slice(i + 1).trim();
      if (name) out.set(name.startsWith("--") ? name : name.toLowerCase(), value);
    }
    return out;
  };
  const styleMethods = {
    getPropertyValue(el, name) { const v = parseStyle(el.getAttribute("style")).get(name); return v === undefined ? "" : v.replace(/\s*!important$/, ""); },
    getPropertyPriority(el, name) { const v = parseStyle(el.getAttribute("style")).get(name); return v && /!important$/.test(v) ? "important" : ""; },
    setProperty(el, name, value, priority) {
      if (el._filledBy) el._filledBy.delete(name); // the page's own value now, not one an animation left
      const map = parseStyle(el.getAttribute("style"));
      if (value === null || value === undefined || value === "") map.delete(name);
      else map.set(name, String(value) + (priority ? " !important" : ""));
      const text = Array.from(map, ([k, v]) => k + ": " + v).join("; ");
      text ? el.setAttribute("style", text) : el.removeAttribute("style");
    },
    removeProperty(el, name) { const old = styleMethods.getPropertyValue(el, name); styleMethods.setProperty(el, name, ""); return old; },
    item(el, i) { return Array.from(parseStyle(el.getAttribute("style")).keys())[i] || ""; },
  };
  const styleOf = (el) => new Proxy({}, {
    get(_, k) {
      if (typeof k !== "string") return undefined;
      if (k === "cssText") return el.getAttribute("style") || "";
      if (k === "length") return parseStyle(el.getAttribute("style")).size;
      if (styleMethods[k]) return (...a) => styleMethods[k](el, ...a);
      if (k === "cssFloat") k = "float";
      return styleMethods.getPropertyValue(el, k.startsWith("--") ? k : kebab(k));
    },
    set(_, k, v) {
      if (k === "cssText") { v ? el.setAttribute("style", String(v)) : el.removeAttribute("style"); return true; }
      if (k === "cssFloat") k = "float";
      styleMethods.setProperty(el, String(k).startsWith("--") ? k : kebab(String(k)), v);
      return true;
    },
    has() { return true; },
  });

  // ---- elements -----------------------------------------------------------------------------
  // An element's scroll state: [scrollLeft, scrollTop, scrollWidth, scrollHeight, clientWidth,
  // clientHeight, clientLeft, clientTop]. The root element's is the viewport's.
  const scrollInfo = (el) => host(OP.SCROLL_INFO, el ? el[ID] : null).split(",").map(Number);
  // `scroll` events: sent once per element after scripts scroll it (Blitz sends them for the user's).
  const scrollPending = new Set();
  const scrolled = (target) => {
    if (scrollPending.has(target)) return;
    scrollPending.add(target);
    setTimeout(() => { scrollPending.delete(target); target.dispatchEvent(new Event("scroll", { bubbles: target === document })); }, 0);
    scheduleResizeCheck();
  };
  const scrollElement = (el, x, y, relative) => {
    const before = scrollInfo(el);
    host(OP.SCROLL_TO, el ? el[ID] : null, x, y, relative);
    const after = scrollInfo(el);
    if (before[0] !== after[0] || before[1] !== after[1]) scrolled(!el || el === document.documentElement ? document : el);
  };
  // scrollTo(x, y) or scrollTo({ left, top }), the missing part staying where it is.
  const scrollCall = (el, x, y, relative) => {
    const now = scrollInfo(el);
    let left, top;
    if (typeof x === "object" && x !== null) { left = x.left; top = x.top; } else { left = x; top = y; }
    left = left === undefined ? (relative ? 0 : now[0]) : Number(left) || 0;
    top = top === undefined ? (relative ? 0 : now[1]) : Number(top) || 0;
    scrollElement(el, left, top, relative);
  };
  const rect = (el) => {
    const [x, y, width, height] = host(OP.RECT, el[ID]).split(",").map(Number);
    return { x, y, width, height, left: x, top: y, right: x + width, bottom: y + height, toJSON() { return { x, y, width, height }; } };
  };
  class Attr {
    constructor(el, name) { this.ownerElement = el; this.name = this.localName = this.nodeName = name; this.namespaceURI = null; this.prefix = null; this.specified = true; }
    get value() { return this.ownerElement.getAttribute(this.name) || ""; }
    set value(v) { this.ownerElement.setAttribute(this.name, v); }
    get nodeValue() { return this.value; }
    get textContent() { return this.value; }
  }
  class Element extends Node {
    get nodeType() { return 1; }
    get localName() { return this._name; }
    get namespaceURI() { return NS[this._ns]; }
    get prefix() { return null; }
    get tagName() { return this._ns === "h" ? this._name.toUpperCase() : this._name; }
    get nodeName() { return this.tagName; }
    get id() { return this.getAttribute("id") || ""; }
    set id(v) { this.setAttribute("id", v); }
    get className() { return this.getAttribute("class") || ""; }
    set className(v) { this.setAttribute("class", v); }
    get classList() { return this._classList || (this._classList = new DOMTokenList(this, "class")); }
    set classList(v) { this.setAttribute("class", v); }
    get slot() { return this.getAttribute("slot") || ""; }
    set slot(v) { this.setAttribute("slot", v); }
    get attributes() {
      const out = this.getAttributeNames().map((n) => new Attr(this, n));
      out.getNamedItem = (n) => out.find((a) => a.name === n) || null;
      out.item = (i) => out[i] || null;
      return out;
    }
    getAttribute(name) { return host(OP.GET_ATTR, this[ID], this._ns === "h" ? String(name).toLowerCase() : String(name)); }
    getAttributeNS(_, name) { return this.getAttribute(name); }
    getAttributeNames() { const s = host(OP.ATTR_NAMES, this[ID]); return s ? s.split(" ") : []; }
    getAttributeNode(name) { return this.hasAttribute(name) ? new Attr(this, name) : null; }
    hasAttribute(name) { return this.getAttribute(name) !== null; }
    hasAttributeNS(_, name) { return this.hasAttribute(name); }
    hasAttributes() { return this.getAttributeNames().length > 0; }
    setAttribute(name, value) {
      name = this._ns === "h" ? String(name).toLowerCase() : String(name);
      value = String(value);
      const watch = observers.size || this._custom;
      const old = watch ? host(OP.GET_ATTR, this[ID], name) : null;
      host(OP.SET_ATTR, this[ID], name, value);
      if (name === "class" || name === "style") restyled.add(this);
      if (this[HANDLERS] && name.startsWith("on")) delete this[HANDLERS][name.slice(2)];
      if ((name === "href" && this._name === "link") || (name === "src" && this._name === "img")) { this._announced = false; announceLoads(this); }
      if (watch) { record("attributes", this, { attributeName: name, oldValue: old }); attributeChanged(this, name, old, value); }
    }
    setAttributeNS(_, name, value) { this.setAttribute(String(name).replace(/^.*:/, ""), value); }
    removeAttribute(name) {
      name = this._ns === "h" ? String(name).toLowerCase() : String(name);
      const old = host(OP.GET_ATTR, this[ID], name);
      if (old === null) return;
      host(OP.REMOVE_ATTR, this[ID], name);
      record("attributes", this, { attributeName: name, oldValue: old });
      attributeChanged(this, name, old, null);
    }
    removeAttributeNS(_, name) { this.removeAttribute(name); }
    toggleAttribute(name, force) {
      const has = this.hasAttribute(name), want = force === undefined ? !has : !!force;
      if (want && !has) this.setAttribute(name, ""); else if (!want && has) this.removeAttribute(name);
      return want;
    }
    get innerHTML() { return host(OP.INNER_HTML, this[ID]); }
    set innerHTML(html) {
      const removed = Array.from(this.childNodes), live = registry.size && connected(this);
      if (live) for (const r of removed) lifecycle(r, "disconnectedCallback");
      host(OP.SET_INNER_HTML, this[ID], html === null ? "" : String(html));
      const added = Array.from(this.childNodes);
      this._hasLoads = /<(link|img)\b/i.test(String(html));
      if (this._hasLoads && connected(this)) announceLoads(this);
      record("childList", this, { removedNodes: removed, addedNodes: added });
      if (registry.size) for (const a of added) { upgradeTree(a); if (live) lifecycle(a, "connectedCallback"); }
    }
    get outerHTML() { return host(OP.OUTER_HTML, this[ID]); }
    set outerHTML(html) {
      const parent = this.parentNode;
      if (!parent) return;
      const holder = document.createElement(parent.nodeType === 1 ? parent.localName : "div");
      holder.innerHTML = html;
      this.replaceWith(...Array.from(holder.childNodes));
    }
    get innerText() { return this.textContent; }
    set innerText(v) { this.textContent = v; }
    get outerText() { return this.textContent; }
    get children() { return elementsOf(this); }
    get childElementCount() { return this.children.length; }
    get firstElementChild() { let n = this.firstChild; while (n && n.nodeType !== 1) n = n.nextSibling; return n; }
    get lastElementChild() { let n = this.lastChild; while (n && n.nodeType !== 1) n = n.previousSibling; return n; }
    querySelector(sel) { return wrap(host(OP.QUERY, this[ID], String(sel))); }
    querySelectorAll(sel) { return list(host(OP.QUERY_ALL, this[ID], String(sel))); }
    matches(sel) { return host(OP.MATCHES, this[ID], String(sel)); }
    webkitMatchesSelector(sel) { return this.matches(sel); }
    closest(sel) {
      for (let n = this; n && n.nodeType === 1; n = n.parentNode) if (n.matches(sel)) return n;
      return null;
    }
    getElementsByTagName(name) { return list(host(OP.QUERY_ALL, this[ID], name === "*" ? "*" : String(name).toLowerCase()), HTMLCollection); }
    getElementsByTagNameNS(_, name) { return this.getElementsByTagName(name); }
    getElementsByClassName(names) {
      const sel = String(names).split(/\s+/).filter(Boolean).map((c) => "." + CSS.escape(c)).join("");
      return sel ? list(host(OP.QUERY_ALL, this[ID], sel), HTMLCollection) : new HTMLCollection();
    }
    append(...items) { insert(this, toNode(items), null); }
    prepend(...items) { insert(this, toNode(items), this.firstChild); }
    replaceChildren(...items) { this.textContent = ""; if (items.length) insert(this, toNode(items), null); }
    insertAdjacentElement(where, el) {
      where = String(where).toLowerCase();
      if (where === "beforebegin") { if (this.parentNode) insert(this.parentNode, el, this); }
      else if (where === "afterbegin") insert(this, el, this.firstChild);
      else if (where === "beforeend") insert(this, el, null);
      else if (where === "afterend") { if (this.parentNode) insert(this.parentNode, el, this.nextSibling); }
      else throw new DOMException("Bad position", "SyntaxError");
      return el;
    }
    insertAdjacentHTML(where, html) {
      const inside = /^(afterbegin|beforeend)$/i.test(where), context = inside ? this : this.parentNode;
      const holder = document.createElement(context && context.nodeType === 1 ? context.localName : "div");
      holder.innerHTML = html;
      const frag = document.createDocumentFragment();
      for (const n of Array.from(holder.childNodes)) frag.appendChild(n);
      this.insertAdjacentElement(where, frag);
    }
    insertAdjacentText(where, text) { this.insertAdjacentElement(where, document.createTextNode(text)); }
    getBoundingClientRect() { return rect(this); }
    getClientRects() { const r = rect(this); return r.width || r.height ? [r] : []; }
    // Scrolling (CSSOM View): sizes and offsets from the layout, and scrolls done by Blitz.
    get clientWidth() { return scrollInfo(this)[4]; }
    get clientHeight() { return scrollInfo(this)[5]; }
    get clientLeft() { return scrollInfo(this)[6]; }
    get clientTop() { return scrollInfo(this)[7]; }
    get scrollWidth() { return scrollInfo(this)[2]; }
    get scrollHeight() { return scrollInfo(this)[3]; }
    get scrollTop() { return scrollInfo(this)[1]; }
    set scrollTop(v) { scrollElement(this, scrollInfo(this)[0], Number(v) || 0, false); }
    get scrollLeft() { return scrollInfo(this)[0]; }
    set scrollLeft(v) { scrollElement(this, Number(v) || 0, scrollInfo(this)[1], false); }
    scrollIntoView(arg) {
      const o = typeof arg === "object" && arg !== null ? arg : { block: arg === false ? "end" : "start" };
      const block = o.block || "start", inline = o.inline || "nearest";
      // Scrollable ancestors first, innermost out, then the page itself (Blitz's part).
      const along = (start, size, view, now, where) => {
        if (where === "nearest") return start < 0 ? now + start : start + size > view ? now + start + size - view : now;
        return now + start - (where === "end" ? view - size : where === "center" ? (view - size) / 2 : 0);
      };
      for (let box = this.parentElement; box && box !== document.documentElement && box !== document.body; box = box.parentElement) {
        const info = scrollInfo(box);
        if (info[3] <= info[5] && info[2] <= info[4]) continue;
        const me = rect(this), them = rect(box);
        const top = along(me.top - them.top - info[7], me.height, info[5], info[1], block);
        const left = along(me.left - them.left - info[6], me.width, info[4], info[0], inline);
        scrollElement(box, left, top, false);
      }
      const before = host(OP.SCROLL_INFO, null);
      host(OP.SCROLL_INTO_VIEW, this[ID], block, inline);
      if (host(OP.SCROLL_INFO, null) !== before) scrolled(document);
    }
    scroll(x, y) { scrollCall(this, x, y, false); }
    scrollTo(x, y) { scrollCall(this, x, y, false); }
    scrollBy(x, y) { scrollCall(this, x, y, true); }
    setPointerCapture() {} releasePointerCapture() {} hasPointerCapture() { return false; }
    getAnimations() { return (this._animations || []).filter((a) => a.playState !== "idle" && (a.playState !== "finished" || a._filled)); }
    animate(keyframes, options) {
      const animation = new Animation(new KeyframeEffect(this, keyframes, options), options && options.timeline !== undefined ? options.timeline : undefined);
      if (options && options.id) animation.id = String(options.id);
      animation.play();
      return animation;
    }
    // A shadow tree is kept (components build and query it) but not drawn: the element's own
    // children stay what shows, which is the fallback content components are written to have.
    attachShadow(init) {
      if (this._shadow) throw new DOMException("This element already has a shadow root", "NotSupportedError");
      const root = new ShadowRoot();
      root.host = this; root.mode = (init && init.mode) || "open"; root.delegatesFocus = !!(init && init.delegatesFocus);
      this._shadow = root;
      return root;
    }
    get shadowRoot() { return this._shadow && this._shadow.mode === "open" ? this._shadow : null; }
    get assignedSlot() { return null; }
    toString() { return "[object " + this.constructor.name + "]"; }
  }
  define(Element.prototype, childNode);
  Object.defineProperties(Element.prototype, siblingElements);

  // Reflects an attribute as a string / boolean property.
  const reflect = (proto, names, kind) => {
    for (const spec of names) {
      const [prop, attr] = Array.isArray(spec) ? spec : [spec, spec.toLowerCase()];
      Object.defineProperty(proto, prop, kind === "bool"
        ? { configurable: true, enumerable: true, get() { return this.hasAttribute(attr); }, set(v) { this.toggleAttribute(attr, !!v); } }
        : kind === "url"
          ? { configurable: true, enumerable: true, get() { const v = this.getAttribute(attr); if (v === null) return ""; const u = parseURL(v, host(OP.LOCATION)); return u ? u[0] : v; }, set(v) { this.setAttribute(attr, v); } }
          : { configurable: true, enumerable: true, get() { return this.getAttribute(attr) || ""; }, set(v) { this.setAttribute(attr, v); } });
    }
  };
  class HTMLElement extends Element {
    constructor() {
      super();
      // `new MyElement()` or an upgrade in progress: either way the object is a wrapper we made.
      const pending = constructing[constructing.length - 1];
      if (pending) {
        if (Object.getPrototypeOf(pending) !== new.target.prototype) Object.setPrototypeOf(pending, new.target.prototype);
        return pending;
      }
      const name = registryNames.get(new.target);
      if (!name) throw new TypeError("Illegal constructor");
      const el = wrap(host(OP.CREATE_ELEMENT, name, "h"));
      el._custom = true;
      Object.setPrototypeOf(el, new.target.prototype);
      return el;
    }
    get style() { return this._style || (this._style = styleOf(this)); }
    set style(v) { this.setAttribute("style", v); }
    get dataset() { return this._dataset || (this._dataset = dataset(this)); }
    get offsetWidth() { return Math.round(rect(this).width); }
    get offsetHeight() { return Math.round(rect(this).height); }
    get offsetLeft() { return Math.round(rect(this).x); }
    get offsetTop() { return Math.round(rect(this).y + global.scrollY); }
    get offsetParent() { return this.parentElement; }
    get tabIndex() { const v = this.getAttribute("tabindex"); return v === null ? (/^(a|button|input|select|textarea)$/.test(this._name) ? 0 : -1) : Number(v) || 0; }
    set tabIndex(v) { this.setAttribute("tabindex", v); }
    get isContentEditable() { return editingHost(this) !== null; }
    get contentEditable() { return this.getAttribute("contenteditable") || "inherit"; }
    set contentEditable(v) { this.setAttribute("contenteditable", v); }
    // A click made by a script does what a click by hand does to the control it lands on,
    // unless a listener says no: a checkbox is ticked, a form submitted, a link followed.
    click() {
      if (this.disabled) return;
      const box = this._name === "input" && /^(checkbox|radio)$/.test(this.type) ? this : null;
      const before = box && box.checked;
      if (box) box.checked = box.type === "radio" ? true : !before;
      const go = this.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, composed: true, view: global, detail: 1 }));
      if (box) {
        if (!go) box.checked = before;
        else if (box.checked !== before) { box.dispatchEvent(new Event("input", { bubbles: true })); box.dispatchEvent(new Event("change", { bubbles: true })); }
        return;
      }
      const control = go && this.closest("button, input, label, a[href]");
      if (!control || control.disabled) return;
      if (control._name === "label") { const to = control.control; if (to && to !== this && !to.contains(this)) to.click(); }
      else if (control._name === "a") { if (!control.hasAttribute("download") && /^(https?|file):/.test(control.href)) global.location.href = control.href; }
      else if (!control.form) return;
      else if (isSubmitter(control)) control.form.requestSubmit(control);
      else if (control.type === "reset") control.form.reset();
    }
    focus() {
      moveFocus(this, true);
      // An editing host that gets the focus gets the caret too (at its start), unless it has it.
      if (editingHost(this) === this && !(theSelection._range && this.contains(theSelection._range.startContainer))) theSelection.collapse(this, 0);
    }
    blur() { if (document.activeElement === this) moveFocus(null, true); }
  }
  reflect(HTMLElement.prototype, ["title", "lang", "dir", "role", ["accessKey", "accesskey"]]);
  reflect(HTMLElement.prototype, ["hidden", "inert", "draggable"], "bool");
  handlerProps(HTMLElement.prototype);
  class SVGElement extends Element {
    get style() { return this._style || (this._style = styleOf(this)); }
    get dataset() { return this._dataset || (this._dataset = dataset(this)); }
    get ownerSVGElement() { return this.closest("svg"); }
    getBBox() { return rect(this); }
    focus() {} blur() {}
  }
  class HTMLUnknownElement extends HTMLElement {}
  // SVG's own classes, one per tag as in a browser (frameworks test links with
  // `instanceof SVGAElement`); `svgClasses` maps tag names to them.
  class SVGGraphicsElement extends SVGElement {}
  class SVGGeometryElement extends SVGGraphicsElement { getTotalLength() { return 0; } }
  const svgClasses = {};
  const svgClass = (name, tags, base) => {
    const cls = { [name]: class extends (base || SVGGraphicsElement) {} }[name];
    for (const t of tags.split(" ")) svgClasses[t] = cls;
    return cls;
  };
  const SVGSVGElement = svgClass("SVGSVGElement", "svg");
  const SVGAElement = svgClass("SVGAElement", "a");
  // `href` is an animated string: its base value is the attribute.
  Object.defineProperty(SVGAElement.prototype, "href", {
    configurable: true,
    get() { const el = this; const v = () => el.getAttribute("href") ?? el.getAttribute("xlink:href") ?? ""; return { get baseVal() { return v(); }, set baseVal(s) { el.setAttribute("href", s); }, get animVal() { return v(); } }; },
  });
  Object.defineProperty(SVGAElement.prototype, "target", { configurable: true, get() { const t = this.getAttribute("target") || ""; return { baseVal: t, animVal: t }; } });
  const svgExports = {
    SVGGraphicsElement, SVGGeometryElement, SVGSVGElement, SVGAElement,
    SVGGElement: svgClass("SVGGElement", "g"), SVGUseElement: svgClass("SVGUseElement", "use"),
    SVGImageElement: svgClass("SVGImageElement", "image"), SVGTextElement: svgClass("SVGTextElement", "text"),
    SVGTSpanElement: svgClass("SVGTSpanElement", "tspan"), SVGForeignObjectElement: svgClass("SVGForeignObjectElement", "foreignObject"),
    SVGPathElement: svgClass("SVGPathElement", "path", SVGGeometryElement), SVGRectElement: svgClass("SVGRectElement", "rect", SVGGeometryElement),
    SVGCircleElement: svgClass("SVGCircleElement", "circle", SVGGeometryElement), SVGEllipseElement: svgClass("SVGEllipseElement", "ellipse", SVGGeometryElement),
    SVGLineElement: svgClass("SVGLineElement", "line", SVGGeometryElement), SVGPolylineElement: svgClass("SVGPolylineElement", "polyline", SVGGeometryElement),
    SVGPolygonElement: svgClass("SVGPolygonElement", "polygon", SVGGeometryElement),
    SVGDefsElement: svgClass("SVGDefsElement", "defs"), SVGSymbolElement: svgClass("SVGSymbolElement", "symbol", SVGElement),
    SVGTitleElement: svgClass("SVGTitleElement", "title", SVGElement), SVGDescElement: svgClass("SVGDescElement", "desc", SVGElement),
    SVGStyleElement: svgClass("SVGStyleElement", "style", SVGElement), SVGScriptElement: svgClass("SVGScriptElement", "script", SVGElement),
    SVGLinearGradientElement: svgClass("SVGLinearGradientElement", "linearGradient", SVGElement), SVGRadialGradientElement: svgClass("SVGRadialGradientElement", "radialGradient", SVGElement),
    SVGStopElement: svgClass("SVGStopElement", "stop", SVGElement), SVGClipPathElement: svgClass("SVGClipPathElement", "clipPath", SVGElement),
    SVGMaskElement: svgClass("SVGMaskElement", "mask", SVGElement), SVGPatternElement: svgClass("SVGPatternElement", "pattern", SVGElement),
    SVGFilterElement: svgClass("SVGFilterElement", "filter", SVGElement), SVGMarkerElement: svgClass("SVGMarkerElement", "marker", SVGElement),
  };

  const tagClasses = {};
  const tag = (names, build) => {
    const cls = build();
    for (const n of names.split(" ")) tagClasses[n] = cls;
    return cls;
  };
  const elementClass = (name, ns) => (ns === "s" ? svgClasses[name] || SVGElement : ns === "m" ? Element : tagClasses[name] || (name.includes("-") ? HTMLElement : /^[a-z][a-z0-9]*$/.test(name) && KNOWN.has(name) ? HTMLElement : HTMLUnknownElement));
  const KNOWN = new Set(("abbr address article aside b bdi bdo cite code dd dfn dt em figcaption figure footer header hgroup i kbd main mark nav noscript rp rt ruby " +
    "s samp section small strong sub summary sup u var wbr search").split(" "));
  const exported = {};
  const simple = (clsName, names) => { exported[clsName] = tag(names, () => ({ [clsName]: class extends HTMLElement {} })[clsName]); };
  for (const [clsName, names] of Object.entries({
    HTMLDivElement: "div", HTMLSpanElement: "span", HTMLParagraphElement: "p", HTMLHeadingElement: "h1 h2 h3 h4 h5 h6", HTMLBodyElement: "body",
    HTMLHeadElement: "head", HTMLHtmlElement: "html", HTMLUListElement: "ul", HTMLOListElement: "ol", HTMLLIElement: "li", HTMLDListElement: "dl",
    HTMLPreElement: "pre", HTMLBRElement: "br", HTMLHRElement: "hr", HTMLTableElement: "table", HTMLTableRowElement: "tr",
    HTMLTableCellElement: "td th", HTMLTableSectionElement: "thead tbody tfoot", HTMLTableCaptionElement: "caption", HTMLTitleElement: "title",
    HTMLQuoteElement: "blockquote q", HTMLPictureElement: "picture", HTMLDetailsElement: "details", HTMLDialogElement: "dialog",
    HTMLSourceElement: "source", HTMLMenuElement: "menu",
    HTMLFieldSetElement: "fieldset", HTMLLegendElement: "legend", HTMLDataListElement: "datalist", HTMLOptGroupElement: "optgroup",
    HTMLProgressElement: "progress", HTMLMeterElement: "meter", HTMLTimeElement: "time", HTMLSlotElement: "slot", HTMLBaseElement: "base",
    HTMLObjectElement: "object", HTMLEmbedElement: "embed", HTMLMapElement: "map", HTMLAreaElement: "area", HTMLOutputElement: "output",
  })) simple(clsName, names);

  // Form controls. `value` and `checked` live with the control in Rust (what the user typed).
  const formOwner = { get() { return this.closest("form"); }, configurable: true };
  const control = (cls) => {
    reflect(cls.prototype, ["name", "placeholder", "autocomplete", ["inputMode", "inputmode"], "pattern", "min", "max", "step", "accept"]);
    reflect(cls.prototype, ["disabled", "required", ["readOnly", "readonly"], "autofocus", "multiple"], "bool");
    Object.defineProperty(cls.prototype, "form", formOwner);
    Object.defineProperties(cls.prototype, {
      labels: { get() { return this.id ? document.querySelectorAll('label[for="' + CSS.escape(this.id) + '"]') : new NodeList(); }, configurable: true },
      validity: { get() { return { valid: true, valueMissing: false }; }, configurable: true },
      willValidate: { get() { return true; }, configurable: true },
    });
    define(cls.prototype, { checkValidity() { return true; }, reportValidity() { return true; }, setCustomValidity() {}, select() {}, setSelectionRange() {} });
    return cls;
  };
  exported.HTMLInputElement = tag("input", () => control(class HTMLInputElement extends HTMLElement {
    get type() { return (this.getAttribute("type") || "text").toLowerCase(); }
    set type(v) { this.setAttribute("type", v); }
    get value() { return host(OP.GET_VALUE, this[ID]); }
    set value(v) { host(OP.SET_VALUE, this[ID], v === null ? "" : String(v)); }
    get defaultValue() { return this.getAttribute("value") || ""; }
    set defaultValue(v) { this.setAttribute("value", v); }
    get checked() { return host(OP.GET_CHECKED, this[ID]); }
    set checked(v) { host(OP.SET_CHECKED, this[ID], !!v); }
    get defaultChecked() { return this.hasAttribute("checked"); }
    set defaultChecked(v) { this.toggleAttribute("checked", !!v); }
    get valueAsNumber() { return Number(this.value); }
    get files() { return []; }
    get selectionStart() { return this.value.length; }
    get selectionEnd() { return this.value.length; }
  }));
  exported.HTMLTextAreaElement = tag("textarea", () => control(class HTMLTextAreaElement extends HTMLElement {
    get type() { return "textarea"; }
    get value() { return host(OP.GET_VALUE, this[ID]); }
    set value(v) { host(OP.SET_VALUE, this[ID], v === null ? "" : String(v)); }
    get defaultValue() { return this.textContent; }
    set defaultValue(v) { this.textContent = v; }
    get textLength() { return this.value.length; }
    get rows() { return Number(this.getAttribute("rows")) || 2; } set rows(v) { this.setAttribute("rows", v); }
    get cols() { return Number(this.getAttribute("cols")) || 20; } set cols(v) { this.setAttribute("cols", v); }
    get selectionStart() { return this.value.length; }
    get selectionEnd() { return this.value.length; }
  }));
  // A canvas draws nothing here, but its 2D context takes every call, measures text as a
  // monospace font would, and reads back as transparent. There is no WebGL (getContext says null).
  class ImageData {
    constructor(a, b, c) {
      if (a instanceof Uint8ClampedArray) { this.data = a; this.width = b; this.height = c === undefined ? a.length / 4 / b : c; }
      else { this.width = a; this.height = b; this.data = new Uint8ClampedArray(Math.max(0, a * b * 4)); }
      this.colorSpace = "srgb";
    }
  }
  const fontSize = (font) => { const m = /(\d+(?:\.\d+)?)px/.exec(font || ""); return m ? Number(m[1]) : 10; };
  class CanvasRenderingContext2D {
    constructor(canvas) {
      this.canvas = canvas; this._stack = [];
      Object.assign(this, { fillStyle: "#000000", strokeStyle: "#000000", font: "10px sans-serif", textAlign: "start", textBaseline: "alphabetic", direction: "inherit",
        lineWidth: 1, lineCap: "butt", lineJoin: "miter", miterLimit: 10, lineDashOffset: 0, globalAlpha: 1, globalCompositeOperation: "source-over",
        shadowBlur: 0, shadowColor: "rgba(0, 0, 0, 0)", shadowOffsetX: 0, shadowOffsetY: 0, filter: "none", imageSmoothingEnabled: true, imageSmoothingQuality: "low",
        letterSpacing: "0px", wordSpacing: "0px", fontKerning: "auto", textRendering: "auto" });
    }
    save() { this._stack.push({ fillStyle: this.fillStyle, strokeStyle: this.strokeStyle, font: this.font, globalAlpha: this.globalAlpha, lineWidth: this.lineWidth }); }
    restore() { const s = this._stack.pop(); if (s) Object.assign(this, s); }
    measureText(text) {
      const size = fontSize(this.font), width = String(text).length * size * 0.6;
      return { width, actualBoundingBoxLeft: 0, actualBoundingBoxRight: width, actualBoundingBoxAscent: size * 0.8, actualBoundingBoxDescent: size * 0.2,
        fontBoundingBoxAscent: size * 0.8, fontBoundingBoxDescent: size * 0.2, emHeightAscent: size * 0.8, emHeightDescent: size * 0.2, alphabeticBaseline: 0, hangingBaseline: size * 0.8, ideographicBaseline: -size * 0.2 };
    }
    getImageData(x, y, w, h) { return new ImageData(Math.abs(w), Math.abs(h)); }
    createImageData(w, h) { return w instanceof ImageData ? new ImageData(w.width, w.height) : new ImageData(Math.abs(w), Math.abs(h)); }
    putImageData() {}
    createLinearGradient() { return { addColorStop() {} }; }
    createRadialGradient() { return { addColorStop() {} }; }
    createConicGradient() { return { addColorStop() {} }; }
    createPattern() { return { setTransform() {} }; }
    getTransform() { return { a: 1, b: 0, c: 0, d: 1, e: 0, f: 0, isIdentity: true, inverse() { return this; } }; }
    getLineDash() { return []; }
    isPointInPath() { return false; }
    isPointInStroke() { return false; }
    getContextAttributes() { return { alpha: true, colorSpace: "srgb", desynchronized: false, willReadFrequently: false }; }
    isContextLost() { return false; }
  }
  for (const name of ["fillRect", "clearRect", "strokeRect", "fillText", "strokeText", "drawImage", "beginPath", "closePath", "moveTo", "lineTo", "bezierCurveTo",
    "quadraticCurveTo", "arc", "arcTo", "ellipse", "rect", "roundRect", "fill", "stroke", "clip", "translate", "scale", "rotate", "transform", "setTransform",
    "resetTransform", "setLineDash", "reset", "drawFocusIfNeeded"]) CanvasRenderingContext2D.prototype[name] = function () {};
  // The smallest transparent PNG, for toDataURL().
  const EMPTY_PNG = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
  exported.HTMLCanvasElement = tag("canvas", () => {
    class HTMLCanvasElement extends HTMLElement {
      get width() { const v = parseInt(this.getAttribute("width"), 10); return v >= 0 ? v : 300; }
      set width(v) { this.setAttribute("width", String(v >>> 0)); }
      get height() { const v = parseInt(this.getAttribute("height"), 10); return v >= 0 ? v : 150; }
      set height(v) { this.setAttribute("height", String(v >>> 0)); }
      getContext(kind) { if (kind !== "2d") return null; return this._context || (this._context = new CanvasRenderingContext2D(this)); }
      toDataURL() { return EMPTY_PNG; }
      toBlob(callback, type) { setTimeout(() => callback(new Blob([binaryToBytes(atob(EMPTY_PNG.split(",")[1]))], { type: type || "image/png" })), 0); }
      captureStream() { throw new DOMException("Canvas capture is not available", "NotSupportedError"); }
      transferControlToOffscreen() { return new OffscreenCanvas(this.width, this.height); }
    }
    return HTMLCanvasElement;
  });
  class OffscreenCanvas extends EventTarget {
    constructor(width, height) { super(); this.width = width; this.height = height; }
    getContext(kind) { if (kind !== "2d") return null; return this._context || (this._context = new CanvasRenderingContext2D(this)); }
    convertToBlob(options) { return Promise.resolve(new Blob([binaryToBytes(atob(EMPTY_PNG.split(",")[1]))], { type: (options && options.type) || "image/png" })); }
    transferToImageBitmap() { return { width: this.width, height: this.height, close() {} }; }
  }
  // Audio and video: nothing is heard or seen in a terminal, but the elements behave as players
  // that can play nothing (`canPlayType` says so): play() resolves and the media ends at once.
  class HTMLMediaElement extends HTMLElement {
    get paused() { return this._paused !== false; }
    get ended() { return !!this._ended; }
    get currentTime() { return this._time || 0; }
    set currentTime(t) { this._time = Number(t) || 0; }
    get duration() { return NaN; }
    get readyState() { return 0; }
    get networkState() { return 0; }
    get volume() { return this._volume === undefined ? 1 : this._volume; }
    set volume(v) { v = Number(v); if (!(v >= 0 && v <= 1)) throw new DOMException("The volume must be between 0 and 1", "IndexSizeError"); this._volume = v; this.dispatchEvent(new Event("volumechange")); }
    get playbackRate() { return this._rate || 1; }
    set playbackRate(v) { this._rate = Number(v) || 1; }
    get defaultPlaybackRate() { return 1; }
    get muted() { return !!this._muted; }
    set muted(v) { this._muted = !!v; }
    get currentSrc() { return this.src; }
    get sinkId() { return ""; }
    get buffered() { return { length: 0, start() { throw new DOMException("No ranges", "IndexSizeError"); }, end() { throw new DOMException("No ranges", "IndexSizeError"); } }; }
    get seekable() { return this.buffered; }
    get played() { return this.buffered; }
    get textTracks() { return []; }
    get error() { return null; }
    canPlayType() { return ""; }
    load() {}
    play() {
      this._paused = false; this._ended = false;
      this.dispatchEvent(new Event("play"));
      setTimeout(() => { this._paused = true; this._ended = true; this.dispatchEvent(new Event("pause")); this.dispatchEvent(new Event("ended")); }, 0);
      return Promise.resolve();
    }
    pause() { if (!this.paused) { this._paused = true; this.dispatchEvent(new Event("pause")); } }
    setSinkId() { return Promise.resolve(); }
    fastSeek(t) { this.currentTime = t; }
    captureStream() { throw new DOMException("Media capture is not available", "NotSupportedError"); }
    addTextTrack() { return { mode: "disabled", cues: [], addCue() {}, removeCue() {} }; }
  }
  reflect(HTMLMediaElement.prototype, ["src", "preload", "crossOrigin"]);
  reflect(HTMLMediaElement.prototype, ["autoplay", "loop", "controls", ["defaultMuted", "muted"]], "bool");
  exported.HTMLMediaElement = HTMLMediaElement;
  exported.HTMLAudioElement = tag("audio", () => class HTMLAudioElement extends HTMLMediaElement {});
  exported.HTMLVideoElement = tag("video", () => {
    class HTMLVideoElement extends HTMLMediaElement { get videoWidth() { return 0; } get videoHeight() { return 0; } requestVideoFrameCallback() { return 0; } cancelVideoFrameCallback() {} }
    reflect(HTMLVideoElement.prototype, ["poster", "width", "height"]);
    reflect(HTMLVideoElement.prototype, ["playsInline"], "bool");
    return HTMLVideoElement;
  });
  exported.HTMLButtonElement = tag("button", () => control(class HTMLButtonElement extends HTMLElement {
    get type() { return (this.getAttribute("type") || "submit").toLowerCase(); }
    set type(v) { this.setAttribute("type", v); }
    get value() { return this.getAttribute("value") || ""; }
    set value(v) { this.setAttribute("value", v); }
  }));
  exported.HTMLOptionElement = tag("option", () => {
    class HTMLOptionElement extends HTMLElement {
      get value() { const v = this.getAttribute("value"); return v === null ? this.textContent.trim() : v; }
      set value(v) { this.setAttribute("value", v); }
      get text() { return this.textContent.trim(); }
      set text(v) { this.textContent = v; }
      get label() { return this.getAttribute("label") || this.text; }
      get selected() { return this._selected === undefined ? this.hasAttribute("selected") : this._selected; }
      set selected(v) { this._selected = !!v; }
      get defaultSelected() { return this.hasAttribute("selected"); }
      get index() { const s = this.closest("select"); return s ? Array.from(s.options).indexOf(this) : 0; }
    }
    reflect(HTMLOptionElement.prototype, ["disabled"], "bool");
    return HTMLOptionElement;
  });
  exported.HTMLSelectElement = tag("select", () => control(class HTMLSelectElement extends HTMLElement {
    get type() { return this.hasAttribute("multiple") ? "select-multiple" : "select-one"; }
    get options() { return this.querySelectorAll("option"); }
    get length() { return this.options.length; }
    get selectedOptions() { return this.options.filter((o) => o.selected); }
    get selectedIndex() { const o = Array.from(this.options); const i = o.findIndex((x) => x.selected); return i < 0 && o.length && !this.hasAttribute("multiple") ? 0 : i; }
    set selectedIndex(i) { Array.from(this.options).forEach((o, n) => { o.selected = n === i; }); }
    get value() { const o = this.options[this.selectedIndex]; return o ? o.value : ""; }
    set value(v) { for (const o of this.options) o.selected = o.value === String(v); }
    item(i) { return this.options[i] || null; }
    add(option, before) { this.insertBefore(option, before || null); }
  }));
  exported.HTMLLabelElement = tag("label", () => {
    class HTMLLabelElement extends HTMLElement {
      get control() { const f = this.htmlFor; return f ? document.getElementById(f) : this.querySelector("input,select,textarea,button"); }
    }
    reflect(HTMLLabelElement.prototype, [["htmlFor", "for"]]);
    Object.defineProperty(HTMLLabelElement.prototype, "form", formOwner);
    return HTMLLabelElement;
  });
  exported.HTMLFormElement = tag("form", () => {
    class HTMLFormElement extends HTMLElement {
      get elements() { return this.querySelectorAll("input,select,textarea,button,fieldset,output"); }
      get length() { return this.elements.length; }
      submit() { internal.submit(this, null); }
      requestSubmit(submitter) {
        if (this.dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true, submitter: submitter || null }))) internal.submit(this, submitter || null);
      }
      reset() { this.dispatchEvent(new Event("reset", { bubbles: true, cancelable: true })); }
      checkValidity() { return true; }
      reportValidity() { return true; }
    }
    reflect(HTMLFormElement.prototype, ["name", "target", "enctype", ["acceptCharset", "accept-charset"], "autocomplete"]);
    reflect(HTMLFormElement.prototype, [["noValidate", "novalidate"]], "bool");
    reflect(HTMLFormElement.prototype, ["action"], "url");
    Object.defineProperty(HTMLFormElement.prototype, "method", {
      configurable: true, get() { const m = (this.getAttribute("method") || "get").toLowerCase(); return m === "post" || m === "dialog" ? m : "get"; }, set(v) { this.setAttribute("method", v); },
    });
    return HTMLFormElement;
  });
  // Elements that are also URLs: <a href>.
  const urlParts = ["protocol", "host", "hostname", "port", "pathname", "search", "hash", "origin", "username", "password"];
  exported.HTMLAnchorElement = tag("a area", () => {
    class HTMLAnchorElement extends HTMLElement {
      get text() { return this.textContent; }
      set text(v) { this.textContent = v; }
      get relList() { return this._relList || (this._relList = new DOMTokenList(this, "rel")); }
      toString() { return this.href; }
    }
    reflect(HTMLAnchorElement.prototype, ["target", "rel", "download", "hreflang", "type", ["referrerPolicy", "referrerpolicy"], "ping"]);
    reflect(HTMLAnchorElement.prototype, ["href"], "url");
    urlParts.forEach((part, i) => Object.defineProperty(HTMLAnchorElement.prototype, part, {
      configurable: true, get() { const u = parseURL(this.getAttribute("href") || "", host(OP.LOCATION)); return u ? u[i + 1] : ""; },
    }));
    return HTMLAnchorElement;
  });
  exported.HTMLImageElement = tag("img", () => {
    class HTMLImageElement extends HTMLElement {
      get complete() { return true; }
      get currentSrc() { return this.hasAttribute("src") ? this.src : ""; }
      get naturalWidth() { return Number(this.getAttribute("width")) || 0; }
      get naturalHeight() { return Number(this.getAttribute("height")) || 0; }
      get width() { return Number(this.getAttribute("width")) || this.offsetWidth; } set width(v) { this.setAttribute("width", v); }
      get height() { return Number(this.getAttribute("height")) || this.offsetHeight; } set height(v) { this.setAttribute("height", v); }
      decode() { return Promise.resolve(); }
    }
    reflect(HTMLImageElement.prototype, ["alt", "srcset", "sizes", "loading", "decoding", ["crossOrigin", "crossorigin"], ["useMap", "usemap"]]);
    reflect(HTMLImageElement.prototype, ["src"], "url");
    return HTMLImageElement;
  });
  exported.HTMLScriptElement = tag("script", () => {
    class HTMLScriptElement extends HTMLElement {
      get text() { return this.textContent; } set text(v) { this.textContent = v; }
    }
    reflect(HTMLScriptElement.prototype, ["type", "charset", ["crossOrigin", "crossorigin"], "integrity", "nonce", ["referrerPolicy", "referrerpolicy"]]);
    reflect(HTMLScriptElement.prototype, ["async", "defer", ["noModule", "nomodule"]], "bool");
    reflect(HTMLScriptElement.prototype, ["src"], "url");
    return HTMLScriptElement;
  });
  exported.HTMLLinkElement = tag("link", () => {
    class HTMLLinkElement extends HTMLElement {
      get relList() { return this._relList || (this._relList = new DOMTokenList(this, "rel")); }
      get sheet() { return null; }
    }
    reflect(HTMLLinkElement.prototype, ["rel", "type", "media", "as", ["crossOrigin", "crossorigin"], "integrity", "hreflang", "sizes"]);
    reflect(HTMLLinkElement.prototype, ["disabled"], "bool");
    reflect(HTMLLinkElement.prototype, ["href"], "url");
    return HTMLLinkElement;
  });
  exported.HTMLStyleElement = tag("style", () => {
    class HTMLStyleElement extends HTMLElement { get sheet() { return null; } }
    reflect(HTMLStyleElement.prototype, ["media", "type", "nonce"]);
    return HTMLStyleElement;
  });
  exported.HTMLMetaElement = tag("meta", () => {
    class HTMLMetaElement extends HTMLElement {}
    reflect(HTMLMetaElement.prototype, ["name", "content", ["httpEquiv", "http-equiv"], "media"]);
    return HTMLMetaElement;
  });
  exported.HTMLIFrameElement = tag("iframe", () => {
    class HTMLIFrameElement extends HTMLElement { get contentWindow() { return null; } get contentDocument() { return null; } }
    reflect(HTMLIFrameElement.prototype, ["name", "sandbox", "allow", "loading", "width", "height", "srcdoc"]);
    reflect(HTMLIFrameElement.prototype, ["src"], "url");
    return HTMLIFrameElement;
  });
  exported.HTMLTemplateElement = tag("template", () => class HTMLTemplateElement extends HTMLElement {
    // Blitz keeps a template's parsed children in the element itself.
    get content() {
      if (!this._content) { this._content = document.createDocumentFragment(); for (const c of Array.from(this.childNodes)) this._content.appendChild(c); }
      return this._content;
    }
  });

  // ---- fragments ----------------------------------------------------------------------------
  // The page tree has no fragment nodes, so a fragment is a detached holder element underneath.
  const FRAGMENT = "lineal-fragment";
  const unfragment = (node) => (node && node._name === FRAGMENT && node._owner ? node._owner : node);
  // A range: the part of a tree between two points, each a node and an offset into it (a
  // position in its text, or among its children). What lies between can be taken out, copied or
  // deleted. Ranges here do not follow later changes to the tree.
  const isText = (node) => node.nodeType === 3 || node.nodeType === 8;
  const lengthOf = (node) => (isText(node) ? node.data.length : node.childNodes.length);
  const indexOf = (node) => { let i = 0; for (let n = node.previousSibling; n; n = n.previousSibling) i++; return i; };
  const holds = (ancestor, node) => { for (let n = node; n; n = n.parentNode) if (n === ancestor) return true; return false; };
  // -1, 0 or 1: whether the point (a, ao) is before, at or after (b, bo).
  const comparePoints = (a, ao, b, bo) => {
    if (a === b) return Math.sign(ao - bo);
    if (holds(b, a)) return -comparePoints(b, bo, a, ao);
    if (holds(a, b)) { let child = b; while (child.parentNode !== a) child = child.parentNode; return indexOf(child) < ao ? 1 : -1; }
    return a.compareDocumentPosition(b) & 4 ? -1 : 1;
  };
  class Range {
    constructor() { this.startContainer = this.endContainer = document; this.startOffset = this.endOffset = 0; }
    get collapsed() { return this.startContainer === this.endContainer && this.startOffset === this.endOffset; }
    get commonAncestorContainer() { let n = this.startContainer; while (n && !holds(n, this.endContainer)) n = n.parentNode; return n; }
    _point(node, offset) {
      if (!(node instanceof Node)) throw new TypeError("A range's boundary must be a node");
      if (offset < 0 || offset > lengthOf(node)) throw new DOMException("The offset is outside the node", "IndexSizeError");
    }
    setStart(node, offset) {
      offset = offset >>> 0; this._point(node, offset);
      if (comparePoints(node, offset, this.endContainer, this.endOffset) > 0 || !holds(this._root(), node)) { this.endContainer = node; this.endOffset = offset; }
      this.startContainer = node; this.startOffset = offset;
    }
    setEnd(node, offset) {
      offset = offset >>> 0; this._point(node, offset);
      if (comparePoints(node, offset, this.startContainer, this.startOffset) < 0 || !holds(this._root(), node)) { this.startContainer = node; this.startOffset = offset; }
      this.endContainer = node; this.endOffset = offset;
    }
    _root() { let n = this.startContainer; while (n.parentNode) n = n.parentNode; return n; }
    _parent(node) { if (!node.parentNode) throw new DOMException("The node has no parent", "InvalidNodeTypeError"); return node.parentNode; }
    setStartBefore(node) { this.setStart(this._parent(node), indexOf(node)); }
    setStartAfter(node) { this.setStart(this._parent(node), indexOf(node) + 1); }
    setEndBefore(node) { this.setEnd(this._parent(node), indexOf(node)); }
    setEndAfter(node) { this.setEnd(this._parent(node), indexOf(node) + 1); }
    collapse(toStart) {
      if (toStart) { this.endContainer = this.startContainer; this.endOffset = this.startOffset; }
      else { this.startContainer = this.endContainer; this.startOffset = this.endOffset; }
    }
    selectNode(node) { const parent = this._parent(node), i = indexOf(node); this.startContainer = this.endContainer = parent; this.startOffset = i; this.endOffset = i + 1; }
    selectNodeContents(node) { this.startContainer = this.endContainer = node; this.startOffset = 0; this.endOffset = lengthOf(node); }
    cloneRange() { const r = new Range(); r.startContainer = this.startContainer; r.startOffset = this.startOffset; r.endContainer = this.endContainer; r.endOffset = this.endOffset; return r; }
    detach() {}
    // What the range holds, as a fragment: taken out of the tree ("extract"), copied ("clone"),
    // or just removed ("delete", which gives nothing back).
    _contents(how) {
      const out = how === "delete" ? null : new DocumentFragment();
      if (this.collapsed) return out;
      const sc = this.startContainer, so = this.startOffset, ec = this.endContainer, eo = this.endOffset;
      const partOf = (node, from, to) => { const copy = node.cloneNode(false); copy.data = node.data.slice(from, to); return copy; };
      if (sc === ec && isText(sc)) {
        if (out) out.appendChild(partOf(sc, so, eo));
        if (how !== "clone") sc.data = sc.data.slice(0, so) + sc.data.slice(eo);
        if (how !== "clone") this.collapse(true);
        return out;
      }
      const common = this.commonAncestorContainer;
      const childToward = (node) => { let n = node; while (n.parentNode !== common) n = n.parentNode; return n; };
      // The children of the common ancestor the range cuts into at its start and end, and those wholly inside it.
      const first = holds(sc, ec) ? null : childToward(sc), last = holds(ec, sc) ? null : childToward(ec);
      const children = Array.from(common.childNodes);
      const from = first ? children.indexOf(first) + 1 : sc === common ? so : 0, to = last ? children.indexOf(last) : ec === common ? eo : children.length;
      const inside = children.slice(from, to);
      // Where the range ends up once its contents are gone.
      let at = [sc, so];
      if (!holds(sc, ec)) { let ref = sc; while (ref.parentNode && !holds(ref.parentNode, ec)) ref = ref.parentNode; at = [ref.parentNode, indexOf(ref) + 1]; }
      const sub = (a, ao, b, bo) => { const r = new Range(); r.startContainer = a; r.startOffset = ao; r.endContainer = b; r.endOffset = bo; return r._contents(how); };
      if (first && first === sc && isText(sc)) {
        if (out) out.appendChild(partOf(sc, so));
        if (how !== "clone") sc.data = sc.data.slice(0, so);
      } else if (first) {
        const inner = sub(sc, so, first, lengthOf(first));
        if (out) { const copy = first.cloneNode(false); copy.appendChild(inner); out.appendChild(copy); }
      }
      for (const child of inside) {
        if (how === "clone") out.appendChild(child.cloneNode(true));
        else if (how === "extract") out.appendChild(child);
        else child.parentNode.removeChild(child);
      }
      if (last && last === ec && isText(ec)) {
        if (out) out.appendChild(partOf(ec, 0, eo));
        if (how !== "clone") ec.data = ec.data.slice(eo);
      } else if (last) {
        const inner = sub(last, 0, ec, eo);
        if (out) { const copy = last.cloneNode(false); copy.appendChild(inner); out.appendChild(copy); }
      }
      if (how !== "clone") { this.startContainer = this.endContainer = at[0]; this.startOffset = this.endOffset = at[1]; }
      return out;
    }
    extractContents() { return this._contents("extract"); }
    cloneContents() { return this._contents("clone"); }
    deleteContents() { this._contents("delete"); }
    insertNode(node) {
      const sc = this.startContainer;
      if (isText(sc)) { const parent = this._parent(sc); parent.insertBefore(node, sc.nodeType === 3 ? sc.splitText(this.startOffset) : sc); }
      else sc.insertBefore(node, sc.childNodes[this.startOffset] || null);
      if (this.collapsed) this.setEnd(node.parentNode, indexOf(node) + 1);
    }
    surroundContents(parent) { const inner = this.extractContents(); this.insertNode(parent); parent.appendChild(inner); this.selectNode(parent); }
    toString() { return this.collapsed ? "" : this.cloneContents().textContent; }
    compareBoundaryPoints(how, other) {
      const mine = how === 0 || how === 3 ? [this.startContainer, this.startOffset] : [this.endContainer, this.endOffset];
      const theirs = how === 0 || how === 1 ? [other.startContainer, other.startOffset] : [other.endContainer, other.endOffset];
      return comparePoints(mine[0], mine[1], theirs[0], theirs[1]);
    }
    comparePoint(node, offset) { return comparePoints(node, offset, this.startContainer, this.startOffset) < 0 ? -1 : comparePoints(node, offset, this.endContainer, this.endOffset) > 0 ? 1 : 0; }
    isPointInRange(node, offset) { return holds(this._root(), node) && this.comparePoint(node, offset) === 0; }
    intersectsNode(node) {
      if (!node.parentNode) return holds(node, this.startContainer);
      const parent = node.parentNode, i = indexOf(node);
      return comparePoints(parent, i, this.endContainer, this.endOffset) < 0 && comparePoints(parent, i + 1, this.startContainer, this.startOffset) > 0;
    }
    // Measured as the element the range lies in: closer is not known here.
    getBoundingClientRect() { let n = this.commonAncestorContainer; while (n && n.nodeType !== 1) n = n.parentNode; return n ? n.getBoundingClientRect() : { x: 0, y: 0, width: 0, height: 0, top: 0, left: 0, right: 0, bottom: 0 }; }
    getClientRects() { return this.collapsed ? [] : [this.getBoundingClientRect()]; }
    createContextualFragment(html) { const holder = document.createElement("div"); holder.innerHTML = html; const out = new DocumentFragment(); for (const n of Array.from(holder.childNodes)) out.appendChild(n); return out; }
  }
  Object.assign(Range, { START_TO_START: 0, START_TO_END: 1, END_TO_END: 2, END_TO_START: 3 });
  Object.assign(Range.prototype, { START_TO_START: 0, START_TO_END: 1, END_TO_END: 2, END_TO_START: 3 });
  // Walking a tree while passing over the nodes a filter doesn't want (`document.createTreeWalker`
  // and `createNodeIterator`). A filter answers 1 to accept a node, 2 to reject it with all that
  // is inside it, 3 to skip just the node.
  const ACCEPT = 1, REJECT = 2;
  class Traversal {
    constructor(root, whatToShow, filter) {
      if (!(root instanceof Node)) throw new TypeError("The root must be a node");
      this.root = root; this.whatToShow = whatToShow === undefined ? 0xffffffff : whatToShow >>> 0; this.filter = filter || null;
    }
    _accept(node) {
      if (!((this.whatToShow >>> (node.nodeType - 1)) & 1)) return 3;
      const f = this.filter;
      return f ? (typeof f === "function" ? f(node) : f.acceptNode(node)) : ACCEPT;
    }
  }
  class TreeWalker extends Traversal {
    constructor(root, whatToShow, filter) { super(root, whatToShow, filter); this.currentNode = root; }
    parentNode() {
      for (let n = this.currentNode; n && n !== this.root;) {
        n = n.parentNode;
        if (n && this._accept(n) === ACCEPT) return (this.currentNode = n);
      }
      return null;
    }
    _child(first) {
      let node = first ? this.currentNode.firstChild : this.currentNode.lastChild;
      while (node) {
        const verdict = this._accept(node);
        if (verdict === ACCEPT) return (this.currentNode = node);
        if (verdict !== REJECT) { const child = first ? node.firstChild : node.lastChild; if (child) { node = child; continue; } }
        while (node) {
          const sibling = first ? node.nextSibling : node.previousSibling;
          if (sibling) { node = sibling; break; }
          const parent = node.parentNode;
          if (!parent || parent === this.root || parent === this.currentNode) return null;
          node = parent;
        }
      }
      return null;
    }
    firstChild() { return this._child(true); }
    lastChild() { return this._child(false); }
    _sibling(next) {
      let node = this.currentNode;
      if (node === this.root) return null;
      for (;;) {
        let sibling = next ? node.nextSibling : node.previousSibling;
        while (sibling) {
          node = sibling;
          const verdict = this._accept(node);
          if (verdict === ACCEPT) return (this.currentNode = node);
          sibling = next ? node.firstChild : node.lastChild;
          if (verdict === REJECT || !sibling) sibling = next ? node.nextSibling : node.previousSibling;
        }
        node = node.parentNode;
        if (!node || node === this.root || this._accept(node) === ACCEPT) return null;
      }
    }
    nextSibling() { return this._sibling(true); }
    previousSibling() { return this._sibling(false); }
    previousNode() {
      let node = this.currentNode;
      while (node !== this.root) {
        let sibling = node.previousSibling;
        while (sibling) {
          node = sibling;
          let verdict = this._accept(node);
          while (verdict !== REJECT && node.lastChild) { node = node.lastChild; verdict = this._accept(node); }
          if (verdict === ACCEPT) return (this.currentNode = node);
          sibling = node.previousSibling;
        }
        if (node === this.root || !node.parentNode) return null;
        node = node.parentNode;
        if (this._accept(node) === ACCEPT) return (this.currentNode = node);
      }
      return null;
    }
    nextNode() {
      let node = this.currentNode, verdict = ACCEPT;
      for (;;) {
        while (verdict !== REJECT && node.firstChild) {
          node = node.firstChild;
          verdict = this._accept(node);
          if (verdict === ACCEPT) return (this.currentNode = node);
        }
        let next = null;
        for (let up = node; up && up !== this.root; up = up.parentNode) {
          if (up.nextSibling) { next = up.nextSibling; break; }
        }
        if (!next) return null;
        node = next;
        verdict = this._accept(node);
        if (verdict === ACCEPT) return (this.currentNode = node);
      }
    }
  }
  class NodeIterator extends Traversal {
    constructor(root, whatToShow, filter) { super(root, whatToShow, filter); this.referenceNode = root; this.pointerBeforeReferenceNode = true; }
    _step(forward) {
      let node = this.referenceNode, before = this.pointerBeforeReferenceNode;
      for (;;) {
        if (forward) {
          if (before) before = false;
          else {
            // The next node in document order, within the root.
            let next = node.firstChild;
            for (let up = node; !next && up && up !== this.root; up = up.parentNode) next = up.nextSibling;
            if (!next) return null;
            node = next;
          }
        } else if (!before) before = true;
        else {
          if (node === this.root) return null;
          let previous = node.previousSibling;
          if (previous) while (previous.lastChild) previous = previous.lastChild;
          node = previous || node.parentNode;
          if (!node) return null;
        }
        if (this._accept(node) === ACCEPT) break;
      }
      this.referenceNode = node; this.pointerBeforeReferenceNode = before;
      return node;
    }
    nextNode() { return this._step(true); }
    previousNode() { return this._step(false); }
    detach() {}
  }
  class DocumentFragment extends Node {
    constructor() {
      super();
      const holder = wrap(host(OP.CREATE_ELEMENT, FRAGMENT, "h"));
      this[ID] = holder[ID];
      this._fragment = true;
      holder._owner = this;
      this._holder = holder;
    }
    get nodeType() { return 11; }
    get nodeName() { return "#document-fragment"; }
    get parentNode() { return null; }
    get children() { return this._holder.children; }
    get childElementCount() { return this._holder.childElementCount; }
    get firstElementChild() { return this._holder.firstElementChild; }
    get lastElementChild() { return this._holder.lastElementChild; }
    querySelector(sel) { return this._holder.querySelector(sel); }
    querySelectorAll(sel) { return this._holder.querySelectorAll(sel); }
    getElementById(id) { return this._holder.querySelector("#" + CSS.escape(id)); }
    append(...items) { insert(this, toNode(items), null); }
    prepend(...items) { insert(this, toNode(items), this.firstChild); }
    replaceChildren(...items) { this._holder.textContent = ""; if (items.length) insert(this, toNode(items), null); }
    cloneNode(deep) {
      const copy = new DocumentFragment();
      if (deep) for (const c of this.childNodes) copy.appendChild(c.cloneNode(true));
      return copy;
    }
  }

  class ShadowRoot extends DocumentFragment {
    constructor() { super(); this.adoptedStyleSheets = []; this.host = null; this.mode = "open"; }
    get innerHTML() { return this._holder.innerHTML; }
    set innerHTML(html) { this._holder.innerHTML = html; }
    get activeElement() { return null; }
    get styleSheets() { return []; }
    get parentNode() { return null; }
    getRootNode(options) { return options && options.composed && this.host ? this.host.getRootNode(options) : this; }
    elementFromPoint(x, y) { return document.elementFromPoint(x, y); }
    getSelection() { return global.getSelection(); }
  }
  // The CSS object model's rule classes. Rules scripts insert through CSSOM aren't applied, but
  // the classes are here: pages test for them (claude.ai checks CSSLayerBlockRule, for cascade
  // layers, which the style engine has).
  class CSSRule {
    constructor(text, type) { this.cssText = String(text || ""); this.type = type || 1; this.parentRule = null; this.parentStyleSheet = null; }
  }
  Object.assign(CSSRule, { STYLE_RULE: 1, CHARSET_RULE: 2, IMPORT_RULE: 3, MEDIA_RULE: 4, FONT_FACE_RULE: 5, PAGE_RULE: 6, KEYFRAMES_RULE: 7, KEYFRAME_RULE: 8, NAMESPACE_RULE: 10, COUNTER_STYLE_RULE: 11, SUPPORTS_RULE: 12, FONT_FEATURE_VALUES_RULE: 14 });
  class CSSGroupingRule extends CSSRule { constructor(text, type) { super(text, type); this.cssRules = []; } insertRule(rule, index) { this.cssRules.splice(index || 0, 0, new CSSRule(rule)); return index || 0; } deleteRule(index) { this.cssRules.splice(index, 1); } }
  class CSSStyleRule extends CSSGroupingRule { get selectorText() { return this.cssText.split("{")[0].trim(); } }
  class CSSConditionRule extends CSSGroupingRule { get conditionText() { return this.cssText.replace(/^@\S+\s*/, "").split("{")[0].trim(); } }
  class CSSMediaRule extends CSSConditionRule { get media() { return { mediaText: this.conditionText }; } }
  class CSSSupportsRule extends CSSConditionRule {}
  class CSSContainerRule extends CSSConditionRule {}
  class CSSLayerBlockRule extends CSSGroupingRule {}
  class CSSLayerStatementRule extends CSSRule {}
  class CSSImportRule extends CSSRule {}
  class CSSFontFaceRule extends CSSRule {}
  class CSSKeyframesRule extends CSSRule {}
  class CSSKeyframeRule extends CSSRule {}
  class CSSNamespaceRule extends CSSRule {}
  class CSSPropertyRule extends CSSRule {}
  class CSSScopeRule extends CSSGroupingRule {}
  class CSSStartingStyleRule extends CSSGroupingRule {}
  class CSSStyleSheet {
    constructor() { this.cssRules = []; this.rules = this.cssRules; this.disabled = false; this.media = { mediaText: "" }; }
    replace(text) { this.replaceSync(text); return Promise.resolve(this); }
    replaceSync(text) { this._text = String(text); }
    insertRule(rule, index) { this.cssRules.splice(index === undefined ? 0 : index, 0, new CSSRule(rule)); return index || 0; }
    deleteRule(index) { this.cssRules.splice(index, 1); }
  }

  // ---- custom elements ----------------------------------------------------------------------
  const registry = new Map(), registryNames = new Map(), waiting = new Map(), constructing = [];
  const upgrade = (el, cls) => {
    if (el._custom) return;
    el._custom = true;
    constructing.push(el);
    // A constructor that throws leaves a plain element: its callbacks must not run on an
    // object that was never set up.
    try { new cls(); } catch (e) { el._custom = false; el._failed = true; Object.setPrototypeOf(el, HTMLElement.prototype); report(e); return; } finally { constructing.pop(); }
    const watched = cls.observedAttributes;
    if (watched && typeof el.attributeChangedCallback === "function") {
      for (const name of watched) { const v = el.getAttribute(name); if (v !== null) guarded(el.attributeChangedCallback, el, [name, null, v, null]); }
    }
  };
  const upgradeTree = (node) => {
    if (!registry.size || node.nodeType !== 1) return;
    const visit = (el) => {
      if (!el._custom && !el._failed && el._name.includes("-")) { const cls = registry.get(el._name); if (cls) upgrade(el, cls); }
      for (const c of el.children) visit(c);
    };
    visit(node);
  };
  const attributeChanged = (el, name, old, value) => {
    if (!el._custom || typeof el.attributeChangedCallback !== "function") return;
    const watched = el.constructor.observedAttributes;
    if (watched && watched.includes(name)) guarded(el.attributeChangedCallback, el, [name, old, value, null]);
  };
  const customElements = {
    define(name, cls) {
      if (registry.has(name)) throw new DOMException("'" + name + "' has already been defined", "NotSupportedError");
      registry.set(name, cls); registryNames.set(cls, name);
      for (const el of document.querySelectorAll(name)) { upgrade(el, cls); if (el._custom && typeof el.connectedCallback === "function") guarded(el.connectedCallback, el, []); }
      const w = waiting.get(name);
      if (w) { waiting.delete(name); w.resolve(cls); }
    },
    get(name) { return registry.get(name); },
    getName(cls) { return registryNames.get(cls) || null; },
    upgrade(root) { upgradeTree(root); },
    whenDefined(name) {
      if (registry.has(name)) return Promise.resolve(registry.get(name));
      let w = waiting.get(name);
      if (!w) { w = {}; w.promise = new Promise((r) => { w.resolve = r; }); waiting.set(name, w); }
      return w.promise;
    },
  };

  // ---- URLs ---------------------------------------------------------------------------------
  // Rust's `url` crate does the parsing: [href, protocol, host, hostname, port, pathname, search, hash, origin, username, password].
  const parseURL = (href, base) => {
    const packed = host(OP.URL_PARSE, String(href), base === undefined || base === null ? null : String(base));
    return packed === null ? null : packed.split("\n");
  };
  const formEncode = (s) => encodeURIComponent(s).replace(/%20/g, "+").replace(/[!'()~]/g, (c) => "%" + c.charCodeAt(0).toString(16).toUpperCase());
  const formDecode = (s) => { try { return decodeURIComponent(s.replace(/\+/g, " ")); } catch (e) { return s; } };
  class URLSearchParams {
    constructor(init) {
      this._list = [];
      this._url = null;
      if (typeof init === "string") {
        for (const pair of init.replace(/^\?/, "").split("&")) {
          if (!pair) continue;
          const i = pair.indexOf("=");
          this._list.push(i < 0 ? [formDecode(pair), ""] : [formDecode(pair.slice(0, i)), formDecode(pair.slice(i + 1))]);
        }
      } else if (init && typeof init[Symbol.iterator] === "function") {
        for (const [k, v] of init) this._list.push([String(k), String(v)]);
      } else if (init && typeof init === "object") {
        for (const k of Object.keys(init)) this._list.push([k, String(init[k])]);
      }
    }
    _changed() { if (this._url) this._url._set("search", this.toString()); }
    get size() { return this._list.length; }
    append(k, v) { this._list.push([String(k), String(v)]); this._changed(); }
    delete(k) { this._list = this._list.filter((p) => p[0] !== k); this._changed(); }
    get(k) { const p = this._list.find((x) => x[0] === k); return p ? p[1] : null; }
    getAll(k) { return this._list.filter((x) => x[0] === k).map((x) => x[1]); }
    has(k) { return this._list.some((x) => x[0] === k); }
    set(k, v) {
      const i = this._list.findIndex((x) => x[0] === k);
      if (i < 0) this._list.push([String(k), String(v)]);
      else { this._list[i][1] = String(v); this._list = this._list.filter((x, n) => n <= i || x[0] !== k); }
      this._changed();
    }
    sort() { this._list.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0)); this._changed(); }
    forEach(f, self) { for (const [k, v] of this._list) f.call(self, v, k, this); }
    keys() { return this._list.map((p) => p[0])[Symbol.iterator](); }
    values() { return this._list.map((p) => p[1])[Symbol.iterator](); }
    entries() { return this._list.map((p) => [p[0], p[1]])[Symbol.iterator](); }
    [Symbol.iterator]() { return this.entries(); }
    toString() { return this._list.map(([k, v]) => formEncode(k) + "=" + formEncode(v)).join("&"); }
  }
  class URL {
    constructor(href, base) {
      const parts = parseURL(href, base);
      if (!parts) throw new TypeError("Invalid URL: " + href);
      this._p = parts;
    }
    static canParse(href, base) { return parseURL(href, base) !== null; }
    static parse(href, base) { try { return new URL(href, base); } catch (e) { return null; } }
    static createObjectURL(blob) {
      const url = "blob:" + parseURL(host(OP.LOCATION))[8] + "/" + crypto.randomUUID();
      if (blob instanceof Blob) blobURLs.set(url, blob);
      return url;
    }
    static revokeObjectURL(url) { blobURLs.delete(String(url)); }
    _set(part, value) {
      const packed = host(OP.URL_SET, this._p[0], part, String(value));
      if (packed !== null) this._p = packed.split("\n");
      if (this._params && part !== "search") this._params = null;
    }
    get href() { return this._p[0]; }
    set href(v) { const parts = parseURL(v); if (!parts) throw new TypeError("Invalid URL"); this._p = parts; this._params = null; }
    get origin() { return this._p[8]; }
    get searchParams() {
      if (!this._params) { this._params = new URLSearchParams(this._p[6]); this._params._url = this; }
      return this._params;
    }
    toString() { return this._p[0]; }
    toJSON() { return this._p[0]; }
  }
  ["protocol", "host", "hostname", "port", "pathname", "search", "hash"].forEach((part, i) => Object.defineProperty(URL.prototype, part, {
    configurable: true, enumerable: true, get() { return this._p[i + 1]; }, set(v) { this._set(part, v); },
  }));
  for (const [part, i] of [["username", 9], ["password", 10]]) Object.defineProperty(URL.prototype, part, { configurable: true, get() { return this._p[i]; }, set(v) { this._set(part, v); } });

  // ---- document -----------------------------------------------------------------------------
  // (`submit`: a form is sent for real; the browser loads what comes back.)
  const internal = { active: null, currentScript: null, readyState: "loading", submit(form, submitter) { host(OP.FORM_SUBMIT, form[ID], submitter ? submitter[ID] : null); } };
  class Document extends Node {
    get nodeType() { return 9; }
    get nodeName() { return "#document"; }
    get documentElement() { return this.querySelector("html") || this.firstElementChild; }
    get head() { return this.querySelector("head"); }
    get body() { return this.querySelector("body"); }
    get title() { const t = this.querySelector("title"); return t ? t.textContent.replace(/\s+/g, " ").trim() : ""; }
    set title(v) {
      let t = this.querySelector("title");
      if (!t) { t = this.createElement("title"); (this.head || this.documentElement).appendChild(t); }
      t.textContent = v;
    }
    get firstElementChild() { let n = this.firstChild; while (n && n.nodeType !== 1) n = n.nextSibling; return n; }
    get children() { return elementsOf(this); }
    get childElementCount() { return this.children.length; }
    get defaultView() { return global; }
    get timeline() { return timeline; }
    getAnimations() { return []; }
    get location() { return global.location; }
    set location(v) { global.location.href = v; }
    get URL() { return host(OP.LOCATION); }
    get documentURI() { return host(OP.LOCATION); }
    get domain() { return global.location.hostname; }
    get referrer() { return ""; }
    get readyState() { return internal.readyState; }
    get currentScript() { return internal.currentScript; }
    get activeElement() { return internal.active && connected(internal.active) ? internal.active : this.body; }
    get hidden() { return false; }
    get visibilityState() { return "visible"; }
    get compatMode() { return "CSS1Compat"; }
    get characterSet() { return "UTF-8"; }
    get contentType() { return "text/html"; }
    get doctype() { return { name: "html", publicId: "", systemId: "", nodeType: 10 }; }
    get scrollingElement() { return this.documentElement; }
    get fullscreenElement() { return null; }
    get styleSheets() { return []; }
    get adoptedStyleSheets() { return this._adopted || (this._adopted = []); }
    set adoptedStyleSheets(v) { this._adopted = Array.from(v); }
    get forms() { return this.querySelectorAll("form"); }
    get images() { return this.querySelectorAll("img"); }
    get links() { return this.querySelectorAll("a[href],area[href]"); }
    get scripts() { return this.querySelectorAll("script"); }
    get fonts() { return { ready: Promise.resolve(), load() { return Promise.resolve([]); }, check() { return true; }, addEventListener() {}, removeEventListener() {} }; }
    get implementation() {
      return {
        hasFeature() { return true; },
        createHTMLDocument(title) {
          const root = document.createElement("html");
          root.innerHTML = "<head>" + (title === undefined ? "" : "<title></title>") + "</head><body></body>";
          if (title !== undefined) root.querySelector("title").textContent = String(title);
          return detachedDocument(root, "text/html");
        },
      };
    }
    createElement(name) {
      name = String(name).toLowerCase();
      const cls = name.includes("-") ? registry.get(name) : null;
      const el = wrap(host(OP.CREATE_ELEMENT, name, "h"));
      if (cls) upgrade(el, cls);
      if (name === "script") { el._fresh = true; freshScripts++; }
      return el;
    }
    createElementNS(ns, name) {
      name = String(name).replace(/^.*:/, "");
      const key = NS_KEY[ns];
      return key ? wrap(host(OP.CREATE_ELEMENT, name, key)) : this.createElement(name);
    }
    createTextNode(data) { return wrap(host(OP.CREATE_TEXT, String(data))); }
    createComment(data) { return wrap(host(OP.CREATE_COMMENT, String(data))); }
    createDocumentFragment() { return new DocumentFragment(); }
    createEvent(kind) {
      const cls = { customevent: CustomEvent, mouseevent: MouseEvent, mouseevents: MouseEvent, keyboardevent: KeyboardEvent, uievent: UIEvent, uievents: UIEvent }[String(kind).toLowerCase()] || Event;
      const ev = new cls("");
      if (cls === CustomEvent) ev.initCustomEvent = function (t, b, c, d) { this.initEvent(t, b, c); this.detail = d; };
      return ev;
    }
    createRange() { return new Range(); }
    createTreeWalker(root, whatToShow, filter) { return new TreeWalker(root, whatToShow, filter); }
    createNodeIterator(root, whatToShow, filter) { return new NodeIterator(root, whatToShow, filter); }
    getElementById(id) { return wrap(host(OP.BY_ID, String(id))); }
    getElementsByName(name) { return this.querySelectorAll('[name="' + CSS.escape(String(name)) + '"]'); }
    querySelector(sel) { return wrap(host(OP.QUERY, this[ID], String(sel))); }
    querySelectorAll(sel) { return list(host(OP.QUERY_ALL, this[ID], String(sel))); }
    getElementsByTagName(name) { return list(host(OP.QUERY_ALL, this[ID], name === "*" ? "*" : String(name).toLowerCase()), HTMLCollection); }
    getElementsByTagNameNS(_, name) { return this.getElementsByTagName(name); }
    getElementsByClassName(names) { return Element.prototype.getElementsByClassName.call(this, names); }
    append(...items) { insert(this, toNode(items), null); }
    importNode(node, deep) { return node.cloneNode(!!deep); }
    adoptNode(node) { if (node.parentNode) detach(node); return node; }
    hasFocus() { return true; }
    getSelection() { return global.getSelection(); }
    elementFromPoint(x, y) { return wrap(host(OP.ELEMENT_FROM_POINT, Number(x), Number(y))); }
    // The topmost element and the elements it sits in (what else overlaps the point is left out).
    elementsFromPoint(x, y) {
      const out = [];
      for (let el = this.elementFromPoint(x, y); el; el = el.parentElement) out.push(el);
      return out;
    }
    // Only "copy" does anything: the selected text (or a text field's) goes to the clipboard.
    execCommand(command) {
      if (String(command).toLowerCase() !== "copy" || !activated()) return false;
      const field = internal.active && /^(input|textarea)$/.test(internal.active._name) ? internal.active : null;
      const text = field ? field.value.slice(field.selectionStart ?? 0, field.selectionEnd ?? field.value.length) || field.value : theSelection.toString();
      host(OP.CLIPBOARD, text);
      return true;
    }
    queryCommandSupported(command) { return String(command).toLowerCase() === "copy"; }
    queryCommandEnabled(command) { return String(command).toLowerCase() === "copy"; }
    open() { return this; } close() {} write() {} writeln() {}
  }
  handlerProps(Document.prototype);
  const document = wrap(host(OP.ROOT));

  // ---- focus and what user events lead to ----------------------------------------------------
  // Moves the focus, with the events that go with it. `fromScript`: tell the page (Rust) too.
  const moveFocus = (to, fromScript) => {
    const from = internal.active && connected(internal.active) ? internal.active : null;
    if (from === to) return;
    if (from) {
      from.dispatchEvent(new FocusEvent("blur", { relatedTarget: to }));
      from.dispatchEvent(new FocusEvent("focusout", { bubbles: true, relatedTarget: to }));
      // A text control tells of its new value when the user leaves it.
      if (from._valueAtFocus !== undefined && from._valueAtFocus !== from.value) from.dispatchEvent(new Event("change", { bubbles: true }));
      from._valueAtFocus = undefined;
    }
    internal.active = to;
    if (fromScript) to ? host(OP.FOCUS, to[ID]) : host(OP.BLUR);
    noteCaret();
    if (to) {
      if (/^(input|textarea|select)$/.test(to._name)) to._valueAtFocus = to.value;
      to.dispatchEvent(new FocusEvent("focus", { relatedTarget: from }));
      to.dispatchEvent(new FocusEvent("focusin", { bubbles: true, relatedTarget: from }));
    }
  };
  // Controls whose state the pending default action is about to change: they get `input` and
  // `change` once it has (see `afterDefault`).
  let toggled = [];
  const isSubmitter = (el) => (el._name === "button" && el.type === "submit") || (el._name === "input" && /^(submit|image)$/.test(el.type));
  // Asks the page's scripts whether a form may be submitted. Returns false if they said no.
  const maySubmit = (form, submitter) => form.dispatchEvent(new SubmitEvent("submit", { bubbles: true, cancelable: true, submitter }));
  // ---- editing: contenteditable, the selection, and what keys do there --------------------------
  // The editing host of a node: the outermost element of the editable run it is in (null if the
  // node isn't editable).
  const editingHost = (node) => {
    let host = null;
    for (let n = node && node.nodeType === 1 ? node : node && node.parentNode; n && n.nodeType === 1; n = n.parentNode) {
      const v = n.getAttribute("contenteditable");
      if (v === null) { if (host) continue; else continue; }
      const l = v.toLowerCase();
      if (l === "false") break;
      if (l === "" || l === "true" || l === "plaintext-only") host = n;
    }
    return host;
  };
  class ClipboardItem {
    constructor(items) { this._items = items || {}; this.types = Object.keys(this._items); this.presentationStyle = "unspecified"; }
    async getType(type) {
      if (!(type in this._items)) throw new DOMException("No " + type + " in this item", "NotFoundError");
      const v = await this._items[type];
      return v instanceof Blob ? v : new Blob([String(v)], { type });
    }
    static supports(type) { return type === "text/plain"; }
  }
  class StaticRange {
    constructor(init) { this.startContainer = init.startContainer; this.startOffset = init.startOffset; this.endContainer = init.endContainer; this.endOffset = init.endOffset; }
    get collapsed() { return this.startContainer === this.endContainer && this.startOffset === this.endOffset; }
  }
  let selectionChangeQueued = false;
  // Tells Rust where to draw the caret: only for a collapsed selection in the editing host that
  // has the focus.
  const noteCaret = () => {
    const r = theSelection._range, hostEl = editingHost(internal.active);
    if (!r || !r.collapsed || !hostEl || !hostEl.contains(r.startContainer)) { host(OP.CARET, null, 0); return; }
    const [node, offset] = asText(hostEl, [r.startContainer, r.startOffset]);
    host(OP.CARET, node.nodeType === 3 ? node[ID] : hostEl[ID], node.nodeType === 3 ? offset : 0);
  };
  const selectionChanged = () => {
    noteCaret();
    if (selectionChangeQueued) return;
    selectionChangeQueued = true;
    setTimeout(() => { selectionChangeQueued = false; if (document) document.dispatchEvent(new Event("selectionchange")); }, 0);
  };
  // The page's one selection: a range, and which end the user is moving.
  class Selection {
    constructor() { this._range = null; this._backward = false; }
    get rangeCount() { return this._range ? 1 : 0; }
    get anchorNode() { return this._range ? (this._backward ? this._range.endContainer : this._range.startContainer) : null; }
    get anchorOffset() { return this._range ? (this._backward ? this._range.endOffset : this._range.startOffset) : 0; }
    get focusNode() { return this._range ? (this._backward ? this._range.startContainer : this._range.endContainer) : null; }
    get focusOffset() { return this._range ? (this._backward ? this._range.startOffset : this._range.endOffset) : 0; }
    get baseNode() { return this.anchorNode; } get baseOffset() { return this.anchorOffset; } get extentNode() { return this.focusNode; } get extentOffset() { return this.focusOffset; }
    get isCollapsed() { return !this._range || this._range.collapsed; }
    get type() { return !this._range ? "None" : this._range.collapsed ? "Caret" : "Range"; }
    get direction() { return !this._range || this._range.collapsed ? "none" : this._backward ? "backward" : "forward"; }
    getRangeAt(i) { if (i !== 0 || !this._range) throw new DOMException("There is no range " + i, "IndexSizeError"); return this._range; }
    addRange(range) { if (!this._range) { this._range = range; this._backward = false; selectionChanged(); } }
    removeRange(range) { if (range === this._range) this.removeAllRanges(); }
    removeAllRanges() { if (this._range) { this._range = null; selectionChanged(); } }
    empty() { this.removeAllRanges(); }
    collapse(node, offset) {
      if (node === null || node === undefined) { this.removeAllRanges(); return; }
      const r = new Range(); r.setStart(node, offset >>> 0); r.collapse(true);
      this._range = r; this._backward = false; selectionChanged();
    }
    setPosition(node, offset) { this.collapse(node, offset); }
    collapseToStart() { if (!this._range) throw new DOMException("There is no selection", "InvalidStateError"); this.collapse(this._range.startContainer, this._range.startOffset); }
    collapseToEnd() { if (!this._range) throw new DOMException("There is no selection", "InvalidStateError"); this.collapse(this._range.endContainer, this._range.endOffset); }
    setBaseAndExtent(anchorNode, anchorOffset, focusNode, focusOffset) {
      const r = new Range();
      if (comparePoints(anchorNode, anchorOffset >>> 0, focusNode, focusOffset >>> 0) <= 0) { r.setStart(anchorNode, anchorOffset >>> 0); r.setEnd(focusNode, focusOffset >>> 0); this._backward = false; }
      else { r.setStart(focusNode, focusOffset >>> 0); r.setEnd(anchorNode, anchorOffset >>> 0); this._backward = true; }
      this._range = r; selectionChanged();
    }
    extend(node, offset) { if (!this._range) throw new DOMException("There is no selection", "InvalidStateError"); this.setBaseAndExtent(this.anchorNode, this.anchorOffset, node, offset); }
    selectAllChildren(node) { const r = new Range(); r.selectNodeContents(node); this._range = r; this._backward = false; selectionChanged(); }
    containsNode(node, partly) {
      if (!this._range) return false;
      if (partly) return this._range.intersectsNode(node);
      const parent = node.parentNode;
      if (!parent) return false;
      const i = indexOf(node);
      return comparePoints(parent, i, this._range.startContainer, this._range.startOffset) >= 0 && comparePoints(parent, i + 1, this._range.endContainer, this._range.endOffset) <= 0;
    }
    deleteFromDocument() { if (this._range) { this._range.deleteContents(); selectionChanged(); } }
    toString() { return this._range ? this._range.toString() : ""; }
    getComposedRanges() { return this._range ? [new StaticRange(this._range)] : []; }
    // Moving or extending by a character, a word, or to the ends of the editing host (lines are
    // not known here: "line" goes to the ends too).
    modify(alter, direction, granularity) {
      if (!this._range) return;
      const node = this.focusNode, host = editingHost(node) || document.body;
      const forward = direction === "forward" || direction === "right";
      const to = granularity === "character" ? stepCaret(host, [node, this.focusOffset], forward, false)
        : granularity === "word" ? stepCaret(host, [node, this.focusOffset], forward, true)
        : forward ? endOf(host) : startOf(host);
      if (!to) return;
      if (alter === "extend") this.extend(to[0], to[1]); else this.collapse(to[0], to[1]);
    }
  }
  const theSelection = new Selection();
  // Caret positions over the text of an editing host.
  const textNodesOf = (host) => { const out = [], w = document.createTreeWalker(host, NodeFilter.SHOW_TEXT); for (let n = w.nextNode(); n; n = w.nextNode()) out.push(n); return out; };
  const startOf = (host) => { const texts = textNodesOf(host); return texts.length ? [texts[0], 0] : [host, 0]; };
  const endOf = (host) => { const texts = textNodesOf(host); const last = texts[texts.length - 1]; return last ? [last, last.data.length] : [host, host.childNodes.length]; };
  // A point as a position in a text node, where one is near.
  const asText = (host, [node, offset]) => {
    if (node.nodeType === 3) return [node, offset];
    const texts = textNodesOf(host);
    const after = texts.find((t) => comparePoints(t, 0, node, offset) >= 0);
    if (after) return [after, 0];
    const last = texts[texts.length - 1];
    return last ? [last, last.data.length] : [node, offset];
  };
  const stepCaret = (host, point, forward, word) => {
    let [node, offset] = asText(host, point);
    if (node.nodeType !== 3) return null;
    const texts = textNodesOf(host);
    let i = texts.indexOf(node);
    const charAt = (n, o) => n.data.charAt(o);
    const one = () => {
      if (forward) {
        if (offset < node.data.length) { offset += /[\ud800-\udbff]/.test(charAt(node, offset)) ? 2 : 1; return true; }
        if (i + 1 < texts.length) { node = texts[++i]; offset = Math.min(1, node.data.length); return true; }
      } else {
        if (offset > 0) { offset -= offset > 1 && /[\udc00-\udfff]/.test(charAt(node, offset - 1)) ? 2 : 1; return true; }
        if (i > 0) { node = texts[--i]; offset = Math.max(0, node.data.length - 1); return true; }
      }
      return false;
    };
    if (!word) return one() ? [node, offset] : null;
    // A word: past any spaces, then past the letters.
    const space = () => /\s/.test(forward ? charAt(node, offset) : charAt(node, offset - 1));
    while (space() && one());
    while (!space() && one()) if (forward ? offset >= node.data.length && i === texts.length - 1 : offset === 0 && i === 0) break;
    return [node, offset];
  };
  // What typing does where nobody handled `beforeinput`: change the text at the selection.
  const editDefault = (host, inputType, data) => {
    const sel = theSelection;
    let r = sel._range;
    if (!r || !host.contains(r.startContainer)) { const [n, o] = endOf(host); sel.collapse(n, o); r = sel._range; }
    if (inputType.startsWith("insert")) {
      if (!r.collapsed) r.deleteContents();
      const plain = (host.getAttribute("contenteditable") || "").toLowerCase() === "plaintext-only";
      const [node, offset] = [r.startContainer, r.startOffset];
      if (inputType === "insertText" || plain) {
        const text = inputType === "insertText" ? data : "\n";
        if (node.nodeType === 3) { node.data = node.data.slice(0, offset) + text + node.data.slice(offset); sel.collapse(node, offset + text.length); }
        else { const t = document.createTextNode(text); node.insertBefore(t, node.childNodes[offset] || null); sel.collapse(t, text.length); }
      } else {
        // A new line: a line break where the caret is (and a second at the very end, so the
        // new empty line shows).
        const br = document.createElement("br");
        if (node.nodeType === 3) { const rest = node.splitText(offset); rest.parentNode.insertBefore(br, rest); sel.collapse(rest, 0); }
        else { node.insertBefore(br, node.childNodes[offset] || null); sel.collapse(node, offset + 1); }
        if (!br.nextSibling) br.parentNode.appendChild(document.createElement("br"));
      }
      return;
    }
    if (!r.collapsed) { r.deleteContents(); sel.collapse(r.startContainer, r.startOffset); return; }
    const forward = inputType === "deleteContentForward" || inputType === "deleteWordForward";
    const [node, offset] = asText(host, [r.startContainer, r.startOffset]);
    // A line break (or other element) right next to the caret goes first.
    const beside = node.nodeType === 3 ? (forward ? (offset === node.data.length ? node.nextSibling : null) : (offset === 0 ? node.previousSibling : null)) : null;
    if (beside && beside.nodeType === 1) { beside.remove(); return; }
    const to = stepCaret(host, [node, offset], forward, inputType.includes("Word"));
    if (!to) return;
    const cut = new Range();
    if (forward) { cut.setStart(node, offset); cut.setEnd(to[0], to[1]); } else { cut.setStart(to[0], to[1]); cut.setEnd(node, offset); }
    cut.deleteContents();
    sel.collapse(cut.startContainer, cut.startOffset);
  };
  // A key pressed in an editing host. Returns false: Rust must do nothing more with it.
  const editKey = (host, init) => {
    const key = init.key || "", sel = theSelection;
    if (!sel._range || !host.contains(sel._range.startContainer)) { const [n, o] = endOf(host); sel.collapse(n, o); }
    if ((init.ctrlKey || init.metaKey) && key.toLowerCase() === "a") { sel.selectAllChildren(host); return false; }
    if (init.ctrlKey || init.metaKey || init.altKey) return true;
    const moves = { ArrowLeft: ["backward", "character"], ArrowRight: ["forward", "character"], ArrowUp: ["backward", "line"], ArrowDown: ["forward", "line"], Home: ["backward", "line"], End: ["forward", "line"] };
    if (moves[key]) { sel.modify(init.shiftKey ? "extend" : "move", moves[key][0], moves[key][1]); return false; }
    const types = { Enter: init.shiftKey ? "insertLineBreak" : "insertParagraph", Backspace: "deleteContentBackward", Delete: "deleteContentForward" };
    const inputType = types[key] || (key.length > 0 && !/^[A-Z][a-zA-Z0-9]+$/.test(key) ? "insertText" : null);
    if (!inputType) return true;
    const data = inputType === "insertText" ? key : null;
    const ranges = sel._range ? [new StaticRange(sel._range)] : [];
    const before = new InputEvent("beforeinput", { bubbles: true, cancelable: true, composed: true, inputType, data, targetRanges: ranges });
    before.isTrusted = true;
    if (!host.dispatchEvent(before)) return false;
    editDefault(host, inputType, data);
    const after = new InputEvent("input", { bubbles: true, composed: true, inputType, data });
    after.isTrusted = true;
    host.dispatchEvent(after);
    return false;
  };
  // A press in an editing host focuses it and puts the caret in what was pressed (at its end:
  // where in the text is not known here).
  const pressEditable = (target) => {
    const host = editingHost(target);
    if (!host) return;
    if (internal.active !== host) moveFocus(host, true);
    if (theSelection._range && host.contains(theSelection._range.startContainer) && target.contains(theSelection._range.startContainer)) return;
    const [n, o] = endOf(target.nodeType === 1 ? target : host);
    theSelection.collapse(n, o);
  };
  // Transient user activation: what clicks and key presses allow for a few seconds (copying).
  let lastActivation = -Infinity;
  const activated = () => host(OP.NOW) - lastActivation < 5000;
  const userEvent = (target, type, init) => {
    if (/^(click|mousedown|mouseup|pointerdown|pointerup|keydown|keyup)$/.test(type)) lastActivation = host(OP.NOW);
    // The user scrolled: an element, or (at the root element) the page, which tells the document.
    if (type === "scroll") {
      const at = target === document.documentElement ? document : target;
      const event = new Event("scroll", { bubbles: at === document });
      event.isTrusted = true;
      at.dispatchEvent(event);
      scheduleResizeCheck();
      return true;
    }
    const Cls = /^(click|dblclick|mouse|contextmenu)/.test(type) ? MouseEvent : /^pointer/.test(type) ? PointerEvent : /^key/.test(type) ? KeyboardEvent : type === "input" ? InputEvent : Event;
    const event = new Cls(type, Object.assign({ bubbles: !/^(mouseenter|mouseleave|pointerenter|pointerleave)$/.test(type), cancelable: type !== "input", composed: true, view: global }, init));
    event.isTrusted = true;
    if (type === "click") event.detail = 1;
    if (type === "input") event.inputType = "insertText";
    let go = target.dispatchEvent(event);
    // In something the page edits, a press puts the focus and caret there, and a click does no
    // more than that (Blitz would otherwise take the focus away again).
    if (go && type === "mousedown") pressEditable(target);
    if (go && type === "click" && editingHost(target)) return false;
    if (!go || target.nodeType !== 1) return go;
    if (type === "click") {
      const control = target.closest("button, input, select, label");
      if (control && !control.disabled) {
        const el = control._name === "label" ? control.control : control;
        if (el && isSubmitter(el) && el.form) go = maySubmit(el.form, el);
        else if (el && el._name === "input" && /^(checkbox|radio)$/.test(el.type)) toggled.push([el, el.checked]);
        else if (el && el._name === "select") toggled.push([el, el.value]);
      }
    } else if (type === "keydown" && editingHost(internal.active)) {
      go = editKey(editingHost(internal.active), init);
    } else if (type === "keydown" && init.key === "Enter" && target._name === "input" && target.form && !/^(checkbox|radio|submit|button|reset|file|image)$/.test(target.type)) {
      // Enter in a text field submits its form.
      go = maySubmit(target.form, null);
    }
    return go;
  };

  // ---- timers -------------------------------------------------------------------------------
  let nextTimer = 1;
  const timers = new Map(); // id -> { at, fn, args, every }
  const wake = () => {
    if (layoutChanged) scheduleResizeCheck();
    if (restyled.size) scheduleRestyleCheck();
    let soonest = -1;
    for (const t of timers.values()) if (soonest < 0 || t.at < soonest) soonest = t.at;
    host(OP.WAKE, soonest < 0 ? -1 : Math.max(0, soonest - host(OP.NOW)));
  };
  const addTimer = (fn, delay, args, every) => {
    if (typeof fn !== "function") { const code = String(fn); fn = () => (0, eval)(code); }
    delay = Math.max(0, Number(delay) || 0);
    const id = nextTimer++;
    timers.set(id, { at: host(OP.NOW) + delay, fn, args, every: every ? Math.max(delay, 4) : 0 });
    wake();
    return id;
  };
  define(global, {
    setTimeout(fn, delay, ...args) { return addTimer(fn, delay, args, false); },
    setInterval(fn, delay, ...args) { return addTimer(fn, delay, args, true); },
    clearTimeout(id) { if (timers.delete(id)) wake(); },
    clearInterval(id) { if (timers.delete(id)) wake(); },
    requestAnimationFrame(fn) { return addTimer(() => fn(host(OP.NOW)), 33, [], false); },
    cancelAnimationFrame(id) { if (timers.delete(id)) wake(); },
    requestIdleCallback(fn) { return addTimer(() => fn({ didTimeout: false, timeRemaining() { return 10; } }), 1, [], false); },
    cancelIdleCallback(id) { if (timers.delete(id)) wake(); },
    setImmediate(fn, ...args) { return addTimer(fn, 0, args, false); },
    clearImmediate(id) { if (timers.delete(id)) wake(); },
  });
  if (typeof global.queueMicrotask !== "function") define(global, { queueMicrotask(fn) { Promise.resolve().then(() => guarded(fn, undefined, [])); } });

  // ---- window -------------------------------------------------------------------------------
  const viewport = () => host(OP.VIEWPORT).split(",").map(Number); // width, height, scrollX, scrollY
  const location = {
    assign(url) { host(OP.NAVIGATE, String(url), false); },
    replace(url) { host(OP.NAVIGATE, String(url), true); },
    reload() { host(OP.NAVIGATE, host(OP.LOCATION), true); },
    toString() { return host(OP.LOCATION); },
    get ancestorOrigins() { return []; },
  };
  Object.defineProperty(location, "href", { enumerable: true, get() { return host(OP.LOCATION); }, set(v) { host(OP.NAVIGATE, String(v), false); } });
  urlParts.forEach((part, i) => Object.defineProperty(location, part, {
    enumerable: true,
    get() { return parseURL(host(OP.LOCATION))[i + 1]; },
    set(v) { const packed = host(OP.URL_SET, host(OP.LOCATION), part, String(v)); if (packed !== null) host(OP.NAVIGATE, packed.split("\n")[0], false); },
  }));
  // The session history as far as it lies within this page: the entry the page was loaded
  // as, and those its scripts added with `pushState`. Moving between these loads nothing; the
  // page is told with `popstate`. Anything further away is another page, and the browser's to
  // load.
  const entries = [{ url: host(OP.LOCATION), state: null }];
  let entry = 0;
  const stateOf = (state) => { try { return clone(state === undefined ? null : state); } catch (e) { throw new DOMException("The state could not be cloned", "DataCloneError"); } };
  const traverse = (delta) => {
    const to = entry + delta;
    if (!delta || to < 0 || to >= entries.length) return false;
    const from = entries[entry].url, url = entries[to].url;
    entry = to;
    host(OP.SET_LOCATION, url, 2);
    host(OP.HISTORY_GO, delta, true);
    global.dispatchEvent(new PopStateEvent("popstate", { state: entries[to].state }));
    if (from !== url && from.split("#")[0] === url.split("#")[0]) global.dispatchEvent(new HashChangeEvent("hashchange", { oldURL: from, newURL: url }));
    return true;
  };
  const history = {
    scrollRestoration: "auto",
    get length() { return entries.length; },
    get state() { return entries[entry].state; },
    pushState(state, _, url) {
      state = stateOf(state);
      host(OP.SET_LOCATION, url === undefined || url === null ? host(OP.LOCATION) : String(url), false);
      entries.length = entry + 1;
      entries.push({ url: host(OP.LOCATION), state });
      entry++;
    },
    replaceState(state, _, url) {
      state = stateOf(state);
      host(OP.SET_LOCATION, url === undefined || url === null ? host(OP.LOCATION) : String(url), true);
      entries[entry] = { url: host(OP.LOCATION), state };
    },
    back() { history.go(-1); }, forward() { history.go(1); },
    // Not at once: the script that asked carries on first, as in a browser.
    go(delta) {
      delta = Math.trunc(Number(delta)) || 0;
      if (!delta) { host(OP.NAVIGATE, host(OP.LOCATION), true); return; }
      setTimeout(() => { if (!traverse(delta)) host(OP.HISTORY_GO, delta, false); }, 0);
    },
  };
  const navigator = {
    userAgent: host(OP.USER_AGENT), appName: "Netscape", appVersion: "5.0", product: "Gecko", vendor: "", platform: "Linux",
    language: "en-US", languages: ["en-US", "en"], onLine: true, cookieEnabled: true, hardwareConcurrency: 2, maxTouchPoints: 0,
    doNotTrack: "1", webdriver: false, pdfViewerEnabled: false, plugins: [], mimeTypes: [],
    sendBeacon() { return true; },
    // Writing goes to the terminal's clipboard, and only just after the user did something (as
    // browsers require); reading isn't possible from here.
    clipboard: {
      writeText(text) {
        if (!activated()) return Promise.reject(new DOMException("Writing to the clipboard needs a click or key press first", "NotAllowedError"));
        host(OP.CLIPBOARD, String(text));
        return Promise.resolve();
      },
      async write(items) {
        for (const item of items) if (item.types.includes("text/plain")) return navigator.clipboard.writeText(await (await item.getType("text/plain")).text());
        throw new DOMException("Only text can be copied here", "NotAllowedError");
      },
      readText() { return Promise.reject(new DOMException("Reading the clipboard is not possible here", "NotAllowedError")); },
      read() { return Promise.reject(new DOMException("Reading the clipboard is not possible here", "NotAllowedError")); },
    },
    get userActivation() { return { isActive: activated(), hasBeenActive: lastActivation > -Infinity }; },
    permissions: { query() { return Promise.resolve({ state: "denied", addEventListener() {} }); } },
  };
  const mediaList = (query) => {
    const mql = new EventTarget();
    mql.media = String(query);
    // A terminal: no motion, no hover, light scheme; widths are compared against the viewport.
    const m = /\(\s*(min|max)-width\s*:\s*([\d.]+)px\s*\)/.exec(mql.media);
    mql.matches = m ? (m[1] === "min" ? viewport()[0] >= Number(m[2]) : viewport()[0] <= Number(m[2])) : /prefers-reduced-motion:\s*reduce|prefers-color-scheme:\s*light/.test(mql.media);
    mql.addListener = (f) => mql.addEventListener("change", f);
    mql.removeListener = (f) => mql.removeEventListener("change", f);
    mql.onchange = null;
    return mql;
  };
  // getComputedStyle: answered by the style engine, one property at a time.
  const SIDES = ["top", "right", "bottom", "left"];
  const computedValue = (el, name) => {
    if (!el || el[ID] === undefined || el.nodeType !== 1) return "";
    const value = host(OP.COMPUTED_STYLE, el[ID], name);
    if (value !== "") return value;
    // Shorthands, put together from their parts.
    if (name === "margin" || name === "padding") {
      const parts = SIDES.map((side) => host(OP.COMPUTED_STYLE, el[ID], name + "-" + side));
      return parts.every((p) => p === parts[0]) ? parts[0] : parts.join(" ");
    }
    if (name === "border-width") return computedValue(el, "border-top-width");
    if (name === "overflow") return computedValue(el, "overflow-x");
    if (name === "transition") return computedValue(el, "transition-property") + " " + computedValue(el, "transition-duration");
    return "";
  };
  const computed = (el, pseudo) => new Proxy({}, {
    get(_, k) {
      // Generated content (::before, ::after) is not something a script can measure here.
      const target = pseudo ? null : el;
      if (k === "getPropertyValue") return (name) => computedValue(target, String(name));
      if (k === "getPropertyPriority") return () => "";
      if (k === "length") return 0;
      if (k === "cssText") return "";
      if (typeof k !== "string") return undefined;
      if (k === "cssFloat") k = "float";
      return computedValue(target, k.startsWith("--") ? k : kebab(k));
    },
    has() { return true; },
  });
  const selection = theSelection;
  // `localStorage` (kept by Rust per site and container, read once into a Map here) and
  // `sessionStorage` (this page's alone).
  const makeStorage = (kept) => {
    let data = null;
    const items = () => data || (data = new Map(kept ? JSON.parse(host(OP.STORAGE_ITEMS)) : []));
    const set = (k, v) => {
      k = String(k); v = String(v);
      if (kept) { try { host(OP.STORAGE_SET, k, v); } catch (e) { throw new DOMException(e.message, "QuotaExceededError"); } }
      items().set(k, v);
    };
    const remove = (k) => { k = String(k); if (kept) host(OP.STORAGE_REMOVE, k); items().delete(k); };
    const api = {
      getItem(k) { k = String(k); return items().has(k) ? items().get(k) : null; },
      setItem: set,
      removeItem: remove,
      clear() { if (kept) host(OP.STORAGE_CLEAR); items().clear(); },
      key(i) { return Array.from(items().keys())[i] ?? null; },
    };
    return new Proxy(api, {
      get(t, k) { if (k === "length") return items().size; if (k in t) return t[k]; return typeof k === "string" && items().has(k) ? items().get(k) : undefined; },
      set(t, k, v) { set(k, v); return true; },
      deleteProperty(t, k) { remove(k); return true; },
      has(t, k) { return k in t || (typeof k === "string" && items().has(k)); },
      ownKeys() { return Array.from(items().keys()); },
      getOwnPropertyDescriptor(t, k) { return items().has(k) ? { value: items().get(k), writable: true, enumerable: true, configurable: true } : undefined; },
    });
  };
  class Observer { constructor(cb) { this._cb = cb; } observe() {} unobserve() {} disconnect() {} takeRecords() { return []; } }
  // The Web Animations API. An animation here keeps honest time (it starts, runs for its
  // duration and finishes when the clock says so, and can be paused, sought and sped up) but
  // shows no in-between: nothing of it is drawn until it is over, when one that fills forwards
  // leaves its last frame on the element. Animation libraries start one, check it against the
  // clock, and wait to be told it finished before they go on.
  const framesOf = (keyframes) => {
    if (Array.isArray(keyframes)) return keyframes.map((f) => ({ ...f }));
    if (!keyframes || typeof keyframes !== "object") return [];
    // One object with a list of values per property.
    const count = Math.max(1, ...Object.values(keyframes).map((v) => (Array.isArray(v) ? v.length : 1)));
    return Array.from({ length: count }, (_, i) => Object.fromEntries(Object.entries(keyframes).map(([k, v]) => [k, Array.isArray(v) ? v[Math.min(i, v.length - 1)] : v])));
  };
  const timingOf = (options) => {
    const o = typeof options === "number" ? { duration: options } : options || {};
    return {
      delay: Number(o.delay) || 0, endDelay: Number(o.endDelay) || 0, fill: o.fill || "auto", iterationStart: Number(o.iterationStart) || 0,
      iterations: o.iterations === undefined ? 1 : Number(o.iterations), duration: o.duration === undefined ? "auto" : o.duration,
      direction: o.direction || "normal", easing: o.easing || "linear",
    };
  };
  const notFrameValues = new Set(["offset", "easing", "composite"]);
  class KeyframeEffect {
    constructor(target, keyframes, options) {
      const from = target instanceof KeyframeEffect ? target : null;
      this.target = from ? from.target : target || null;
      this.pseudoElement = from ? from.pseudoElement : (options && options.pseudoElement) || null;
      this.composite = (options && options.composite) || "replace"; this.iterationComposite = "replace";
      this._frames = from ? framesOf(from._frames) : framesOf(keyframes);
      this._timing = from ? { ...from._timing } : timingOf(options);
      this._animation = null;
    }
    getKeyframes() { return this._frames.map((f, i, all) => ({ offset: null, easing: "linear", composite: "auto", ...f, computedOffset: typeof f.offset === "number" ? f.offset : all.length > 1 ? i / (all.length - 1) : 1 })); }
    setKeyframes(keyframes) { this._frames = framesOf(keyframes); }
    getTiming() { return { ...this._timing }; }
    updateTiming(timing) {
      for (const [k, v] of Object.entries(timing || {})) if (v !== undefined && k in this._timing) this._timing[k] = v;
      if (this._animation) this._animation._update(false);
    }
    _duration() { const d = Number(this._timing.duration); return d > 0 ? d : 0; }
    _active() { const d = this._duration(); return d ? d * this._timing.iterations : 0; }
    _end() { return Math.max(0, this._timing.delay + this._active() + this._timing.endDelay); }
    getComputedTiming() {
      const t = this._timing, duration = this._duration(), activeDuration = this._active();
      const fill = t.fill === "auto" ? "none" : t.fill;
      const localTime = this._animation ? this._animation.currentTime : null;
      let progress = null, currentIteration = null;
      if (localTime !== null) {
        const before = localTime < t.delay, after = localTime >= t.delay + activeDuration;
        const shown = before ? fill === "backwards" || fill === "both" : after ? fill === "forwards" || fill === "both" : true;
        if (shown) {
          const active = Math.min(Math.max(localTime - t.delay, 0), activeDuration);
          const overall = t.iterationStart + (duration ? active / duration : after ? t.iterations : 0);
          if (overall === Infinity) { currentIteration = Infinity; progress = 1; }
          else {
            // At the very end of an iteration that is the last, the iteration is complete rather than a new one begun.
            const ended = after && overall > 0 && Number.isInteger(overall);
            currentIteration = ended ? overall - 1 : Math.floor(overall);
            const within = ended ? 1 : overall - currentIteration;
            const backwards = t.direction === "reverse" || (t.direction === "alternate" && currentIteration % 2 === 1) || (t.direction === "alternate-reverse" && currentIteration % 2 === 0);
            progress = backwards ? 1 - within : within;
          }
        }
      }
      return { ...t, fill, duration, activeDuration, endTime: this._end(), localTime, progress, currentIteration };
    }
    // What the effect shows now: the frame nearest to where it is, or nothing while it shows nothing.
    _frame() {
      const { progress } = this.getComputedTiming();
      if (progress === null || !this._frames.length) return null;
      return this._frames[Math.round(progress * (this._frames.length - 1))];
    }
  }
  const timeline = { get currentTime() { return host(OP.NOW); }, duration: null };
  class AnimationPlaybackEvent extends Event {
    constructor(type, init) { super(type, init); this.currentTime = init && init.currentTime !== undefined ? init.currentTime : null; this.timelineTime = init && init.timelineTime !== undefined ? init.timelineTime : null; }
  }
  class Animation extends EventTarget {
    constructor(effect, tl) {
      super();
      this.effect = effect || null;
      if (effect) effect._animation = this;
      this.timeline = tl === undefined ? timeline : tl;
      this.id = ""; this.replaceState = "active"; this.pending = false;
      this.onfinish = null; this.oncancel = null; this.onremove = null;
      // The time on the timeline at which the animation was at 0, while it runs; and the time it
      // is held at, while it is paused or finished.
      this._start = null; this._hold = null; this._rate = 1;
      this._timer = 0; this._done = false; this._filled = null;
      this._promise();
      this.ready = Promise.resolve(this);
    }
    _promise() {
      this.finished = new Promise((resolve, reject) => { this._resolve = resolve; this._reject = reject; });
      this.finished.catch(() => {});
    }
    // An element knows its animations, for `getAnimations()`.
    _listed() {
      const el = this.effect && this.effect.target;
      if (!el) return;
      if (!el._animations) el._animations = [];
      if (!el._animations.includes(this)) el._animations.push(this);
    }
    _now() { const t = this.timeline ? this.timeline.currentTime : null; return typeof t === "number" ? t : null; }
    _end() { return this.effect && this.effect._end ? this.effect._end() : 0; }
    get currentTime() {
      if (this._hold !== null) return this._hold;
      const now = this._now();
      return this._start === null || now === null ? null : (now - this._start) * this._rate;
    }
    set currentTime(time) {
      if (time === null || time === undefined) return;
      time = Number(time);
      const now = this._now();
      if (this._hold !== null || this._start === null || now === null || this._rate === 0) this._hold = time;
      else this._start = now - time / this._rate;
      this._update(true);
    }
    get startTime() { return this._start; }
    set startTime(time) {
      const before = this.currentTime;
      this._start = time === null || time === undefined ? null : Number(time);
      if (this._start === null) this._hold = before;
      else if (this._rate !== 0) this._hold = null;
      if (this._start !== null) this._listed();
      this._update(true);
    }
    get playbackRate() { return this._rate; }
    set playbackRate(rate) {
      const before = this.currentTime;
      this._rate = Number(rate) || 0;
      if (before !== null) this.currentTime = before; else this._update(false);
    }
    updatePlaybackRate(rate) { this.playbackRate = rate; }
    get playState() {
      const time = this.currentTime;
      if (time === null) return "idle";
      if (this._start === null) return "paused";
      if ((this._rate > 0 && time >= this._end()) || (this._rate < 0 && time <= 0)) return "finished";
      return "running";
    }
    // Brings everything that follows from the time in line with it: whether the animation has
    // finished (and telling of it, once), what it leaves on the element, and when to look again.
    _update(sought) {
      const now = this._now(), end = this._end();
      if (this._start !== null && now !== null) {
        const time = sought ? this.currentTime : (now - this._start) * this._rate;
        if (this._rate > 0 && time >= end) this._hold = sought ? time : end;
        else if (this._rate < 0 && time <= 0) this._hold = sought ? time : 0;
        else if (this._rate !== 0) {
          if (sought && this._hold !== null) this._start = now - this._hold / this._rate;
          this._hold = null;
        }
      }
      const state = this.playState;
      if (state === "finished" && !this._done) {
        this._done = true;
        this._fill();
        this._resolve(this);
        this._tell("finish");
      } else if (state !== "finished" && this._done) {
        this._done = false;
        this._unfill();
        this._promise();
      }
      if (this._timer) { timers.delete(this._timer); this._timer = 0; }
      if (state === "running" && this._rate !== 0) {
        const left = this._rate > 0 ? (end - this.currentTime) / this._rate : this.currentTime / -this._rate;
        if (left < Infinity) this._timer = addTimer(() => this._tick(), Math.max(0, Math.ceil(left)), [], false);
      }
    }
    _tick() {
      this._timer = 0;
      // Within a millisecond of its end is at its end: clocks are not finer than that.
      const now = this._now(), end = this._end();
      if (this.playState === "running" && now !== null) {
        const left = this._rate > 0 ? end - this.currentTime : this.currentTime;
        if (left <= Math.abs(this._rate)) this._start = now - (this._rate > 0 ? end : 0) / this._rate;
      }
      this._update(false);
    }
    // Events are told of after the code that caused them is done, as a browser does.
    _tell(type) {
      addTimer(() => {
        if (type === "finish" && this.playState !== "finished") return; // it went on again meanwhile
        const event = new AnimationPlaybackEvent(type, { currentTime: this.currentTime, timelineTime: this._now() });
        if (typeof this["on" + type] === "function") guarded(this["on" + type], this, [event]);
        this.dispatchEvent(event);
      }, 0, [], false);
    }
    // A finished animation that fills forwards goes on showing its last frame. Here that frame
    // is written to the element's own style, and taken back if the animation is cancelled or
    // restarted, unless the page has set that property itself since.
    _fill() {
      const el = this.effect && this.effect.target, frame = this.effect && this.effect._frame && this.effect._frame();
      if (!frame || !el || !el.style || this.effect.pseudoElement) return;
      this._filled = new Map();
      for (const [k, v] of Object.entries(frame)) {
        if (notFrameValues.has(k) || v === null || v === undefined) continue;
        const name = k.startsWith("--") ? k : kebab(k === "cssFloat" ? "float" : k === "cssOffset" ? "offset" : k);
        const before = styleMethods.getPropertyValue(el, name);
        styleMethods.setProperty(el, name, String(v));
        this._filled.set(name, [before, styleMethods.getPropertyValue(el, name)]);
        (el._filledBy || (el._filledBy = new Map())).set(name, this);
      }
    }
    _unfill() {
      const el = this.effect && this.effect.target, filled = this._filled;
      this._filled = null;
      if (!filled || !el || !el._filledBy) return;
      for (const [name, [before, mine]] of filled) {
        if (el._filledBy.get(name) !== this) continue;
        if (styleMethods.getPropertyValue(el, name) === mine) styleMethods.setProperty(el, name, before);
        el._filledBy.delete(name);
      }
    }
    play() {
      const time = this.currentTime, end = this._end(), now = this._now();
      if (this._rate > 0 && (time === null || time < 0 || time >= end)) this._hold = 0;
      else if (this._rate < 0 && (time === null || time <= 0 || time > end)) {
        if (end === Infinity) throw new DOMException("An animation without an end cannot be played backwards", "InvalidStateError");
        this._hold = end;
      } else if (this._rate === 0 && time === null) this._hold = 0;
      if (this._hold !== null && now !== null) {
        this._start = this._rate ? now - this._hold / this._rate : now;
        if (this._rate) this._hold = null;
      }
      this._listed();
      this._update(false);
    }
    pause() {
      if (this._start === null && this._hold !== null) return;
      const time = this.currentTime;
      this._hold = time === null ? (this._rate >= 0 ? 0 : this._end()) : time;
      this._start = null;
      this._update(false);
    }
    finish() {
      const end = this._end(), now = this._now();
      if (this._rate === 0 || (this._rate > 0 && end === Infinity)) throw new DOMException("This animation has no end to finish at", "InvalidStateError");
      const limit = this._rate > 0 ? end : 0;
      this._start = now === null ? 0 : now - limit / this._rate;
      this._hold = limit;
      this._update(true);
    }
    cancel() {
      if (this.playState !== "idle") {
        this._unfill();
        if (!this._done) this._reject(new DOMException("The animation was cancelled", "AbortError"));
        this._promise();
        this._tell("cancel");
      }
      this._hold = this._start = null; this._done = false;
      if (this._timer) { timers.delete(this._timer); this._timer = 0; }
      const list = this.effect && this.effect.target && this.effect.target._animations;
      if (list && list.includes(this)) list.splice(list.indexOf(this), 1);
    }
    reverse() {
      const before = this.currentTime;
      this._rate = -this._rate;
      if (before !== null && this._start !== null && this._hold === null && this._rate) this._start = this._now() - before / this._rate;
      this.play();
    }
    // Makes what the animation shows now the element's own style, for good.
    commitStyles() {
      const kept = this._filled;
      this._fill();
      const el = this.effect && this.effect.target;
      if (this._filled && el && el._filledBy) for (const name of this._filled.keys()) el._filledBy.delete(name);
      this._filled = kept;
    }
    persist() { this.replaceState = "persisted"; }
  }
  // Transitions and animations finish at once here (see `engine::resolve`), so the events that
  // say so are sent soon after an element's class or style changed, if it has a transition or
  // animation at all. Code that waits for them (to swap content in, to remove an element) then
  // gets on with it.
  const restyled = new Set();
  let restyleCheck = 0;
  const seconds = (list) => Math.max(0, ...String(list).split(",").map((t) => (/ms\s*$/.test(t) ? parseFloat(t) / 1000 : parseFloat(t)) || 0));
  const finishAnimations = () => {
    restyleCheck = 0;
    const elements = Array.from(restyled).slice(0, 300);
    restyled.clear();
    const wanted = heard.has("transitionend") || heard.has("animationend") || heard.has("animationstart") || heard.has("transitionstart");
    if (!wanted) return;
    for (const el of elements) {
      if (!connected(el)) continue;
      const duration = seconds(host(OP.COMPUTED_STYLE, el[ID], "transition-duration"));
      if (duration > 0) {
        for (const property of host(OP.COMPUTED_STYLE, el[ID], "transition-property").split(",")) {
          const propertyName = property.trim();
          if (propertyName && propertyName !== "none") el.dispatchEvent(new TransitionEvent("transitionend", { bubbles: true, cancelable: true, propertyName, elapsedTime: duration }));
        }
      }
      const animation = host(OP.COMPUTED_STYLE, el[ID], "animation-name");
      if (!animation || animation === "none") { el._animation = undefined; continue; }
      if (animation === el._animation) continue;
      el._animation = animation;
      const forever = /infinite/.test(host(OP.COMPUTED_STYLE, el[ID], "animation-iteration-count"));
      const elapsedTime = seconds(host(OP.COMPUTED_STYLE, el[ID], "animation-duration"));
      for (const animationName of animation.split(",").map((n) => n.trim())) {
        el.dispatchEvent(new AnimationEvent("animationstart", { bubbles: true, animationName }));
        if (!forever) el.dispatchEvent(new AnimationEvent("animationend", { bubbles: true, animationName, elapsedTime }));
      }
    }
  };
  const scheduleRestyleCheck = () => {
    if (restyleCheck || !restyled.size) return;
    restyleCheck = -1;
    restyleCheck = addTimer(finishAnimations, 0, [], false);
  };
  // Reports an element's size when it is first observed and whenever it has changed. Sizes are
  // compared after the page was changed (see `layoutChanged`), not continuously.
  const resizeObservers = new Set();
  let resizeCheck = 0;
  const sizeOf = (el) => { const r = rect(el); return [r.width, r.height]; };
  let resizePause = 250;
  const checkResizes = () => {
    resizeCheck = 0;
    const touched = layoutChanged;
    layoutChanged = false;
    let reported = false;
    checkIntersections();
    for (const ob of Array.from(resizeObservers)) {
      const entries = [];
      for (const [el, last] of ob._targets) {
        const [w, h] = connected(el) ? sizeOf(el) : [0, 0];
        if (last && last[0] === w && last[1] === h) continue;
        ob._targets.set(el, [w, h]);
        const box = [{ inlineSize: w, blockSize: h }];
        entries.push({ target: el, contentRect: { x: 0, y: 0, width: w, height: h, top: 0, left: 0, right: w, bottom: h }, borderBoxSize: box, contentBoxSize: box, devicePixelContentBoxSize: box });
      }
      if (entries.length) { reported = true; guarded(ob._cb, ob, [entries, ob]); }
    }
    // Sizes also change without any script touching the page (a stylesheet arriving), so look
    // again now and then: soon after activity, rarely when all is quiet.
    resizePause = touched || reported ? 250 : Math.min(resizePause * 2, 4000);
    if ((resizeObservers.size || intersectionObservers.size) && !resizeCheck) resizeCheck = addTimer(checkResizes, resizePause, [], false);
  };
  // (Size and visibility observers are checked together.)
  const scheduleResizeCheck = () => {
    if ((!resizeObservers.size && !intersectionObservers.size) || resizeCheck === -1) return;
    // A check is waiting already: bring it forward.
    if (resizeCheck) timers.delete(resizeCheck);
    resizeCheck = -1; // (adding the timer calls `wake`, which comes back here)
    resizeCheck = addTimer(checkResizes, 0, [], false);
  };
  class ResizeObserver {
    constructor(cb) { this._cb = cb; this._targets = new Map(); }
    observe(el) { if (!el || el[ID] === undefined) throw new TypeError("ResizeObserver.observe needs an Element"); this._targets.set(el, null); resizeObservers.add(this); scheduleResizeCheck(); }
    unobserve(el) { this._targets.delete(el); if (!this._targets.size) resizeObservers.delete(this); }
    disconnect() { this._targets.clear(); resizeObservers.delete(this); }
  }
  // Everything in the page counts as in view (there is no telling what a terminal has scrolled
  // to that would be worth withholding content for): each observed element is reported once.
  // Whether elements show within a root (the viewport, or an element), worked out from the
  // layout after the page changes or scrolls; ancestors that scroll clip what shows of them.
  const intersectionObservers = new Set();
  const margins = (text, w, h) => {
    const parts = String(text || "0px").trim().split(/\s+/).map((p, i) => (p.endsWith("%") ? (parseFloat(p) / 100) * (i % 2 ? w : h) : parseFloat(p) || 0));
    const [t, r = t, b = t, l = r] = parts;
    return [t, r, b, l];
  };
  const clipBy = (a, b) => ({ left: Math.max(a.left, b.left), top: Math.max(a.top, b.top), right: Math.min(a.right, b.right), bottom: Math.min(a.bottom, b.bottom) });
  const areaOf = (r) => Math.max(0, r.right - r.left) * Math.max(0, r.bottom - r.top);
  const checkIntersections = () => {
    for (const ob of Array.from(intersectionObservers)) {
      const entries = [];
      const [vw, vh] = viewport();
      // An element root shows its padding box.
      let root = { left: 0, top: 0, right: vw, bottom: vh };
      if (ob.root && ob.root[ID] !== undefined && ob.root !== document) {
        const r = rect(ob.root), info = scrollInfo(ob.root);
        root = { left: r.left + info[6], top: r.top + info[7], right: r.left + info[6] + info[4], bottom: r.top + info[7] + info[5] };
      }
      const [mt, mr, mb, ml] = margins(ob.rootMargin, root.right - root.left, root.bottom - root.top);
      root = { left: root.left - ml, top: root.top - mt, right: root.right + mr, bottom: root.bottom + mb };
      for (const [el, last] of ob._targets) {
        const box = rect(el);
        let shown = connected(el) && (!ob.root || ob.root === document || ob.root.contains(el)) ? clipBy(box, root) : { left: 0, top: 0, right: 0, bottom: 0 };
        for (let up = el.parentElement; up && up !== ob.root && up !== document.documentElement && areaOf(shown) > 0; up = up.parentElement) {
          const info = scrollInfo(up);
          if (info[3] > info[5] || info[2] > info[4]) { const r = rect(up); shown = clipBy(shown, { left: r.left + info[6], top: r.top + info[7], right: r.left + info[6] + info[4], bottom: r.top + info[7] + info[5] }); }
        }
        const area = areaOf(box), seen = areaOf(shown);
        const touching = connected(el) && shown.right >= shown.left && shown.bottom >= shown.top && (seen > 0 || (area === 0 && areaOf(root) > 0 && box.left >= root.left && box.right <= root.right && box.top >= root.top && box.bottom <= root.bottom));
        const ratio = area > 0 ? seen / area : touching ? 1 : 0;
        // Which threshold the ratio has reached: a change of that is what gets reported.
        const step = touching ? ob.thresholds.filter((t) => ratio >= t).length : -1;
        if (last !== null && last === step) continue;
        ob._targets.set(el, step);
        const visible = { x: shown.left, y: shown.top, left: shown.left, top: shown.top, right: Math.max(shown.left, shown.right), bottom: Math.max(shown.top, shown.bottom), width: Math.max(0, shown.right - shown.left), height: Math.max(0, shown.bottom - shown.top) };
        entries.push({ target: el, isIntersecting: touching, intersectionRatio: ratio, boundingClientRect: box, intersectionRect: touching ? visible : { x: 0, y: 0, left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 },
          rootBounds: { x: root.left, y: root.top, left: root.left, top: root.top, right: root.right, bottom: root.bottom, width: root.right - root.left, height: root.bottom - root.top }, time: host(OP.NOW) });
      }
      if (entries.length) guarded(ob._cb, ob, [entries, ob]);
    }
  };
  class IntersectionObserver {
    constructor(cb, options) {
      options = options || {};
      this._cb = cb; this.root = options.root || null; this.rootMargin = options.rootMargin || "0px 0px 0px 0px"; this.scrollMargin = options.scrollMargin || "0px";
      this.thresholds = [].concat(options.threshold === undefined ? 0 : options.threshold).map(Number).sort((a, b) => a - b);
      this._targets = new Map(); this.delay = 0; this.trackVisibility = false;
    }
    observe(el) { if (!el || el[ID] === undefined) throw new TypeError("IntersectionObserver.observe needs an Element"); if (!this._targets.has(el)) this._targets.set(el, null); intersectionObservers.add(this); scheduleResizeCheck(); }
    unobserve(el) { this._targets.delete(el); if (!this._targets.size) intersectionObservers.delete(this); }
    disconnect() { this._targets.clear(); intersectionObservers.delete(this); }
    takeRecords() { return []; }
  }
  const CSS = {
    // As the style engine itself would decide an @supports rule.
    supports(a, b) { return host(OP.CSS_SUPPORTS, b === undefined ? String(a) : "(" + a + ": " + b + ")"); },
    escape(s) { return String(s).replace(/[^a-zA-Z0-9_ -￿-]/g, (c) => "\\" + (/[0-9a-zA-Z]/.test(c) ? c.charCodeAt(0).toString(16) + " " : c)).replace(/^-?\d/, (c) => "\\3" + c.slice(-1) + " "); },
  };
  // `performance`: the clock, and the marks and measures scripts set against it (User Timing).
  // Nothing is recorded about resources or navigation.
  const timings = []; // marks and measures, oldest first
  const timed = (name, entryType, startTime, duration, detail) => {
    const entry = { name: String(name), entryType, startTime, duration, detail: detail === undefined ? null : detail, toJSON() { return { name: this.name, entryType, startTime, duration }; } };
    timings.push(entry);
    if (timings.length > 1000) timings.splice(0, 200); // scripts that never clear theirs must not pile them up
    return entry;
  };
  const markTime = (at) => {
    if (typeof at === "number") return at;
    for (let i = timings.length - 1; i >= 0; i--) if (timings[i].entryType === "mark" && timings[i].name === at) return timings[i].startTime;
    throw new DOMException("There is no mark named '" + at + "'", "SyntaxError");
  };
  const clearTimings = (entryType, name) => {
    for (let i = timings.length - 1; i >= 0; i--) if (timings[i].entryType === entryType && (name === undefined || timings[i].name === String(name))) timings.splice(i, 1);
  };
  const performance = {
    timeOrigin: Date.now() - host(OP.NOW),
    now() { return host(OP.NOW); },
    mark(name, options) { return timed(name, "mark", options && typeof options.startTime === "number" ? options.startTime : host(OP.NOW), 0, options && options.detail); },
    measure(name, start, end) {
      const o = start !== null && typeof start === "object" ? start : { start, end };
      const now = host(OP.NOW);
      let from = o.start === undefined || o.start === null ? undefined : markTime(o.start), to = o.end === undefined || o.end === null ? undefined : markTime(o.end);
      if (typeof o.duration === "number") { if (from === undefined && to !== undefined) from = to - o.duration; else if (to === undefined) to = (from === undefined ? 0 : from) + o.duration; }
      if (from === undefined) from = 0;
      if (to === undefined) to = now;
      return timed(name, "measure", from, to - from, o.detail);
    },
    clearMarks(name) { clearTimings("mark", name); }, clearMeasures(name) { clearTimings("measure", name); },
    clearResourceTimings() {}, setResourceTimingBufferSize() {},
    getEntries() { return timings.slice(); },
    getEntriesByName(name, type) { return timings.filter((e) => e.name === String(name) && (type === undefined || e.entryType === type)); },
    getEntriesByType(type) { return timings.filter((e) => e.entryType === type); },
    timing: { navigationStart: Date.now() - host(OP.NOW) }, navigation: { type: 0 },
    toJSON() { return { timeOrigin: this.timeOrigin }; },
  };
  const utf8Encode = (s) => {
    s = String(s === undefined ? "" : s);
    const out = [];
    for (let i = 0; i < s.length; i++) {
      let c = s.charCodeAt(i);
      if (c >= 0xd800 && c < 0xdc00 && i + 1 < s.length) { const d = s.charCodeAt(i + 1); if (d >= 0xdc00 && d < 0xe000) { c = 0x10000 + ((c - 0xd800) << 10) + (d - 0xdc00); i++; } }
      if (c >= 0xd800 && c < 0xe000) c = 0xfffd;
      if (c < 0x80) out.push(c);
      else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
      else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
      else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    }
    return new Uint8Array(out);
  };
  const utf8Decode = (bytes) => {
    let out = "";
    for (let i = 0; i < bytes.length;) {
      const b = bytes[i++];
      let c, need;
      if (b < 0x80) { out += String.fromCharCode(b); continue; }
      if (b >= 0xc2 && b < 0xe0) { c = b & 31; need = 1; } else if (b >= 0xe0 && b < 0xf0) { c = b & 15; need = 2; } else if (b >= 0xf0 && b < 0xf5) { c = b & 7; need = 3; } else { out += "�"; continue; }
      let ok = i + need <= bytes.length;
      for (let k = 0; ok && k < need; k++) { const n = bytes[i + k]; if ((n & 0xc0) !== 0x80) ok = false; else c = (c << 6) | (n & 63); }
      if (!ok) { out += "�"; continue; }
      i += need;
      out += c >= 0x10000 ? String.fromCharCode(0xd800 + ((c - 0x10000) >> 10), 0xdc00 + ((c - 0x10000) & 1023)) : String.fromCharCode(c);
    }
    return out;
  };
  class TextEncoder {
    get encoding() { return "utf-8"; }
    encode(s) { return utf8Encode(s); }
    encodeInto(s, dest) { const b = utf8Encode(s), n = Math.min(b.length, dest.length); dest.set(b.subarray(0, n)); return { read: s.length, written: n }; }
  }
  class TextDecoder {
    constructor(label) { this.encoding = String(label || "utf-8").toLowerCase(); this.fatal = false; this.ignoreBOM = false; }
    decode(input) {
      if (input === undefined) return "";
      const bytes = input instanceof Uint8Array ? input : new Uint8Array(input.buffer ? input.buffer.slice(input.byteOffset, input.byteOffset + input.byteLength) : input);
      const start = bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf ? 3 : 0;
      return utf8Decode(start ? bytes.subarray(start) : bytes);
    }
  }
  const B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const btoa = (s) => {
    s = String(s);
    let out = "";
    for (let i = 0; i < s.length; i += 3) {
      const a = s.charCodeAt(i), b = s.charCodeAt(i + 1), c = s.charCodeAt(i + 2);
      if (a > 255 || b > 255 || c > 255) throw new DOMException("The string contains characters outside of the Latin1 range", "InvalidCharacterError");
      out += B64[a >> 2] + B64[((a & 3) << 4) | (b >> 4 || 0)] + (isNaN(b) ? "=" : B64[((b & 15) << 2) | (c >> 6 || 0)]) + (isNaN(c) ? "=" : B64[c & 63]);
    }
    return out;
  };
  const atob = (s) => {
    s = String(s).replace(/[\t\n\f\r ]/g, "").replace(/=+$/, "");
    if (/[^A-Za-z0-9+/]/.test(s) || s.length % 4 === 1) throw new DOMException("The string is not correctly encoded", "InvalidCharacterError");
    let out = "", bits = 0, acc = 0;
    for (const ch of s) {
      acc = (acc << 6) | B64.indexOf(ch); bits += 6;
      if (bits >= 8) { bits -= 8; out += String.fromCharCode((acc >> bits) & 255); }
    }
    return out;
  };
  // What `URL.createObjectURL` handed out addresses for.
  const blobURLs = new Map();
  // Values sent between a page and its workers cross as text: JSON, with what JSON cannot say
  // (undefined, dates, maps, sets, bytes, things referred to twice) spelled out as `{$: kind}`.
  // Objects are numbered in the order they are met, the same on both sides, for references.
  const uncloneable = () => new DOMException("The value could not be cloned", "DataCloneError");
  const pack = (v, seen) => {
    if (v === undefined) return { $: "u" };
    if (typeof v === "number" && !Number.isFinite(v)) return { $: "n", v: String(v) };
    if (typeof v === "bigint") return { $: "i", v: String(v) };
    if (v === null || typeof v !== "object") { if (typeof v === "function" || typeof v === "symbol") throw uncloneable(); return v; }
    if (seen.has(v)) return { $: "ref", v: seen.get(v) };
    if (v instanceof EventTarget || v instanceof Promise || v instanceof WeakMap || v instanceof WeakSet) throw uncloneable();
    seen.set(v, seen.size);
    if (v instanceof Date) return { $: "d", v: v.getTime() };
    if (v instanceof RegExp) return { $: "r", v: v.source, f: v.flags };
    if (v instanceof ArrayBuffer) return { $: "b", v: bytesToBinary(new Uint8Array(v)) };
    if (ArrayBuffer.isView(v)) return { $: "t", k: v.constructor.name, v: bytesToBinary(new Uint8Array(v.buffer, v.byteOffset, v.byteLength)) };
    if (v instanceof Blob) return { $: "l", t: v.type, n: v instanceof File ? v.name : undefined, v: bytesToBinary(v._bytes) };
    if (v instanceof Map) return { $: "m", v: Array.from(v, ([k, x]) => [pack(k, seen), pack(x, seen)]) };
    if (v instanceof Set) return { $: "s", v: Array.from(v, (x) => pack(x, seen)) };
    if (v instanceof Error) return { $: "e", n: v.name, m: v.message, s: typeof v.stack === "string" ? v.stack : undefined };
    if (v instanceof CryptoKey) return { $: "k", a: pack(v.algorithm, seen), u: v.usages, x: v.extractable, v: bytesToBinary(v._raw) };
    if (Array.isArray(v)) return Array.from(v, (x) => pack(x, seen));
    const out = {};
    for (const k of Object.keys(v)) out[k] = pack(v[k], seen);
    return "$" in out ? { $: "o", v: out } : out;
  };
  const unpack = (v, met) => {
    if (v === null || typeof v !== "object") return v;
    const made = (out) => { met.push(out); return out; };
    if (Array.isArray(v)) { const out = made([]); for (const x of v) out.push(unpack(x, met)); return out; }
    const plain = (from) => { const out = made({}); for (const k of Object.keys(from)) out[k] = unpack(from[k], met); return out; };
    switch (v.$) {
      case undefined: return plain(v);
      case "o": return plain(v.v);
      case "u": return undefined;
      case "n": return Number(v.v);
      case "i": return BigInt(v.v);
      case "ref": return met[v.v];
      case "d": return made(new Date(v.v));
      case "r": return made(new RegExp(v.v, v.f));
      case "b": return made(binaryToBytes(v.v).buffer);
      case "t": { const bytes = binaryToBytes(v.v), Kind = global[v.k]; return made(v.k === "DataView" ? new DataView(bytes.buffer) : typeof Kind === "function" && Kind.BYTES_PER_ELEMENT ? new Kind(bytes.buffer, 0, bytes.length / Kind.BYTES_PER_ELEMENT) : bytes); }
      case "l": return made(v.n === undefined ? new Blob([binaryToBytes(v.v)], { type: v.t }) : new File([binaryToBytes(v.v)], v.n, { type: v.t }));
      case "m": { const out = made(new Map()); for (const [k, x] of v.v) { const key = unpack(k, met); out.set(key, unpack(x, met)); } return out; }
      case "s": { const out = made(new Set()); for (const x of v.v) out.add(unpack(x, met)); return out; }
      case "k": return made(new CryptoKey(unpack(v.a, []), v.u, binaryToBytes(v.v), v.x));
      case "e": { const Kind = typeof global[v.n] === "function" && global[v.n].prototype instanceof Error ? global[v.n] : Error; const out = made(new Kind(v.m)); out.name = v.n; if (v.s) out.stack = v.s; return out; }
      default: return plain(v);
    }
  };
  const packed = (value) => JSON.stringify(pack(value, new Map()));
  const unpacked = (text) => unpack(JSON.parse(text), []);
  // A WebSocket: the connection itself is Rust's (see `websocket.rs`); this keeps its state and
  // turns what arrives into events.
  const sockets = new Map();
  class WebSocket extends EventTarget {
    constructor(url, protocols) {
      super();
      let href;
      try { href = new URL(String(url), host(OP.LOCATION)); } catch (e) { throw new DOMException("'" + url + "' is not a valid address", "SyntaxError"); }
      if (href.protocol === "http:") href.protocol = "ws:"; else if (href.protocol === "https:") href.protocol = "wss:";
      if ((href.protocol !== "ws:" && href.protocol !== "wss:") || href.hash) throw new DOMException("'" + url + "' is not a WebSocket address", "SyntaxError");
      const list = protocols === undefined ? [] : typeof protocols === "string" ? [protocols] : Array.from(protocols, String);
      if (new Set(list).size !== list.length || list.some((p) => !/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(p))) throw new DOMException("Invalid subprotocol list", "SyntaxError");
      this.url = href.href; this.readyState = 0; this.protocol = ""; this.extensions = ""; this.bufferedAmount = 0; this.binaryType = "blob";
      try { this._id = host(OP.WS_OPEN, this.url, list.join(",")); } catch (e) { throw new DOMException(e.message, "SecurityError"); }
      sockets.set(this._id, this);
    }
    send(data) {
      if (this.readyState === 0) throw new DOMException("The WebSocket is still connecting", "InvalidStateError");
      if (this.readyState !== 1) return;
      if (typeof data === "string") host(OP.WS_SEND, this._id, data, false);
      else host(OP.WS_SEND, this._id, bytesToBinary(toBytes(data)), true);
    }
    close(code, reason) {
      if (code !== undefined && code !== 1000 && !(code >= 3000 && code <= 4999)) throw new DOMException("The close code must be 1000 or 3000-4999", "InvalidAccessError");
      if (this.readyState >= 2) return;
      this.readyState = 2;
      host(OP.WS_CLOSE, this._id, code === undefined ? 1000 : code, reason === undefined ? "" : String(reason));
    }
  }
  for (const [i, name] of ["CONNECTING", "OPEN", "CLOSING", "CLOSED"].entries()) { WebSocket[name] = i; WebSocket.prototype[name] = i; }
  handlerProps(WebSocket.prototype, null, ["open", "message", "error", "close"]);
  const socketEvent = (id, kind, a, b, c) => {
    const socket = sockets.get(id);
    if (!socket) return;
    if (kind === "open") { socket.readyState = 1; socket.protocol = a; socket.dispatchEvent(new Event("open")); }
    else if (kind === "text") socket.dispatchEvent(new MessageEvent("message", { data: a, origin: new URL(socket.url).origin }));
    else if (kind === "binary") {
      const bytes = binaryToBytes(a);
      socket.dispatchEvent(new MessageEvent("message", { data: socket.binaryType === "arraybuffer" ? bytes.buffer : new Blob([bytes]), origin: new URL(socket.url).origin }));
    } else if (kind === "error") socket.dispatchEvent(new Event("error"));
    else if (kind === "close") {
      socket.readyState = 3;
      sockets.delete(id);
      socket.dispatchEvent(new CloseEvent("close", { code: a, reason: b, wasClean: c }));
    }
  };
  // ---- WebAssembly (run by Rust: see `wasm.rs`) ------------------------------------------------
  // Everything wasm is a numbered handle in Rust; values cross as text tokens. A call that
  // reaches an import (a JavaScript function) stops there: the import runs here and the call
  // goes on with what it returned.
  const WasmError = (name) => { const E = class extends Error { constructor(message) { super(message); this.name = name; } }; Object.defineProperty(E, "name", { value: name }); return E; };
  const CompileError = WasmError("CompileError"), LinkError = WasmError("LinkError"), RuntimeError = WasmError("RuntimeError");
  // Rust says which kind of error with a prefix ("LinkError: ...").
  const wasmHost = (op, a, b, c, d) => {
    try { return host(op, a, b, c, d); } catch (e) {
      const m = /^(CompileError|LinkError|RuntimeError|TypeError|RangeError): ([\s\S]*)$/.exec(e && e.message || "");
      if (!m) throw e;
      const Kind = { CompileError, LinkError, RuntimeError, TypeError, RangeError }[m[1]];
      throw new Kind(m[2]);
    }
  };
  const wasmRefs = [undefined], wasmRefIds = new Map(); // externref values JavaScript gave to wasm
  const WASM_HANDLE = Symbol("wasm handle");
  const toToken = (type, v) => {
    switch (type) {
      case "i32": return String(Number(v) | 0);
      case "i64": if (typeof v === "number") throw new TypeError("An i64 must be given as a BigInt"); return "i" + BigInt.asIntN(64, BigInt(v));
      case "f32": case "f64": { const n = Number(v); return Object.is(n, -0) ? "-0" : String(n); }
      case "externref": {
        if (v === null) return "n";
        let h = wasmRefIds.get(v);
        if (h === undefined) { h = wasmRefs.length; wasmRefs.push(v); wasmRefIds.set(v, h); }
        return "x" + h;
      }
      case "funcref":
        if (v === null) return "n";
        if (typeof v === "function" && v[WASM_HANDLE] !== undefined) return "f" + v[WASM_HANDLE];
        throw new TypeError("Only functions exported by WebAssembly can go in a funcref");
      default: throw new TypeError("A " + type + " cannot come from JavaScript");
    }
  };
  const fromToken = (t) => {
    if (t === "n") return null;
    switch (t[0]) {
      case "i": return BigInt(t.slice(1));
      case "x": return wasmRefs[+t.slice(1)];
      case "f": return wasmFunction(+t.slice(1));
      default: return Number(t);
    }
  };
  // Memories JavaScript holds a buffer of (handle -> [buffer, version]). When some memory moved
  // or grew (the generation changed), the buffers of those that did are detached; the others
  // stay as they are (one instance's memory growing must not detach another's).
  let wasmGeneration = -1;
  const memoryBuffers = new Map();
  const memorySync = (h) => wasmHost(OP.WASM_MEMORY_SYNC, h).split("\t").map(Number);
  const noteGeneration = (generation) => {
    if (generation === wasmGeneration) return;
    wasmGeneration = generation;
    for (const [h, [buffer, version]] of Array.from(memoryBuffers)) {
      if (memorySync(h)[1] === version) continue;
      hostDetach(buffer);
      memoryBuffers.delete(h);
    }
  };
  const links = new Map(); // link -> the JavaScript functions an instance imports, by import index
  // Rust frees what JavaScript has let go of: a page may make thousands of instances (Brave
  // Search's bot check makes one for every hash). Each handle's wrapper is registered here; a
  // memory's buffer is detached before its bytes go.
  const wasmFree = typeof FinalizationRegistry === "function" ? new FinalizationRegistry(([kind, handle]) => {
    if (kind === "e") {
      const held = memoryBuffers.get(handle);
      if (held) { hostDetach(held[0]); memoryBuffers.delete(handle); }
      wasmFunctions.delete(handle);
      wasmObjects.delete(handle);
    }
    let gone = "";
    try { gone = host(OP.WASM_FREE, kind, handle); } catch (e) { /* the world is going away */ }
    // The space these were in is gone: so are the functions its instances imported.
    for (const l of String(gone).split(",")) if (l) links.delete(+l);
  }) : null;
  const tracked = (wrapper, kind, handle) => { if (wasmFree) wasmFree.register(wrapper, [kind, handle]); return wrapper; };
  // Caches of wrappers by handle that don't keep them alive.
  const weakGet = (map, handle) => { const ref = map.get(handle); return ref && ref.deref(); };
  const weakSet = (map, handle, value) => map.set(handle, typeof WeakRef === "function" ? new WeakRef(value) : { deref: () => value });
  let nextLink = 1;
  // Runs a call to its end, doing the imports it asks for along the way.
  const wasmSteps = (first) => {
    let step = first;
    for (;;) {
      const parts = step.split("\t");
      noteGeneration(+parts[1]);
      if (parts[0] === "r") {
        const values = parts.slice(2).filter((t) => t !== "").map(fromToken);
        return values.length === 0 ? undefined : values.length === 1 ? values[0] : values;
      }
      const [, , call, link, index, returns, ...args] = parts;
      let reply;
      try {
        const value = links.get(+link)[+index](...args.filter((t) => t !== "").map(fromToken));
        const types = returns ? returns.split(",") : [];
        const values = types.length === 1 ? [value] : types.length === 0 ? [] : Array.from(value);
        reply = types.map((t, i) => toToken(t, values[i])).join("\t");
      } catch (e) {
        if (call !== "0") host(OP.WASM_ABORT, +call);
        throw e;
      }
      // Call 0: the function called was the import itself; what it returned is the result.
      if (call === "0") step = "r\t" + wasmGeneration + "\t" + reply;
      else step = wasmHost(OP.WASM_RESUME, +call, reply);
    }
  };
  const wasmFunctions = new Map();
  const wasmFunction = (handle) => {
    let f = weakGet(wasmFunctions, handle);
    if (f) return f;
    const [params] = host(OP.WASM_FUNC_TYPE, handle).split("\t").map((s) => (s ? s.split(",") : []));
    f = function (...args) { return wasmSteps(wasmHost(OP.WASM_CALL, handle, params.map((t, i) => toToken(t, args[i])).join("\t"))); };
    Object.defineProperty(f, "length", { value: params.length });
    Object.defineProperty(f, "name", { value: String(handle) });
    f[WASM_HANDLE] = handle;
    weakSet(wasmFunctions, handle, f);
    tracked(f, "e", handle);
    return f;
  };
  const made = (Kind, handle) => { const o = Object.create(Kind.prototype); o[WASM_HANDLE] = handle; return o; };
  const wasmObjects = new Map(); // handle -> the Memory, Table or Global for it
  const wasmObject = (Kind, handle) => { let o = weakGet(wasmObjects, handle); if (!o) { o = made(Kind, handle); weakSet(wasmObjects, handle, o); tracked(o, "e", handle); } return o; };
  class Memory {
    constructor(descriptor) {
      if (!descriptor || descriptor.initial === undefined) throw new TypeError("A memory needs an initial size");
      this[WASM_HANDLE] = wasmHost(OP.WASM_MEMORY_NEW, Number(descriptor.initial), descriptor.maximum === undefined ? -1 : Number(descriptor.maximum));
      weakSet(wasmObjects, this[WASM_HANDLE], this);
      tracked(this, "e", this[WASM_HANDLE]);
    }
    get buffer() {
      const h = this[WASM_HANDLE];
      let held = memoryBuffers.get(h);
      if (!held) {
        const [generation, version] = memorySync(h);
        noteGeneration(generation);
        held = [hostBuffer(h), version];
        memoryBuffers.set(h, held);
      }
      return held[0];
    }
    grow(delta) { const [old, generation] = wasmHost(OP.WASM_MEMORY_GROW, this[WASM_HANDLE], Number(delta)).split("\t"); noteGeneration(+generation); return +old; }
  }
  class Table {
    constructor(descriptor, value) {
      const element = descriptor && descriptor.element;
      this[WASM_HANDLE] = wasmHost(OP.WASM_TABLE_NEW, String(element), Number(descriptor.initial), descriptor.maximum === undefined ? -1 : Number(descriptor.maximum),
        value === undefined ? "n" : toToken(element === "anyfunc" ? "funcref" : String(element), value));
      weakSet(wasmObjects, this[WASM_HANDLE], this);
      tracked(this, "e", this[WASM_HANDLE]);
    }
    get length() { return +host(OP.WASM_TABLE, this[WASM_HANDLE], "size", 0, ""); }
    get(index) { return fromToken(wasmHost(OP.WASM_TABLE, this[WASM_HANDLE], "get", Number(index), "")); }
    set(index, value) { const type = host(OP.WASM_TABLE, this[WASM_HANDLE], "type", 0, ""); wasmHost(OP.WASM_TABLE, this[WASM_HANDLE], "set", Number(index), value === undefined ? "n" : toToken(type, value)); }
    grow(delta, value) { const type = host(OP.WASM_TABLE, this[WASM_HANDLE], "type", 0, ""); return +wasmHost(OP.WASM_TABLE, this[WASM_HANDLE], "grow", Number(delta), value === undefined ? "n" : toToken(type, value)); }
  }
  class Global {
    constructor(descriptor, value) {
      const type = descriptor && descriptor.value;
      const token = value === undefined ? (type === "i64" ? "i0" : type === "externref" || type === "anyfunc" || type === "funcref" ? "n" : "0") : toToken(type === "anyfunc" ? "funcref" : type, value);
      this[WASM_HANDLE] = wasmHost(OP.WASM_GLOBAL_NEW, String(type), !!descriptor.mutable, token);
      weakSet(wasmObjects, this[WASM_HANDLE], this);
      tracked(this, "e", this[WASM_HANDLE]);
    }
    get value() { return fromToken(wasmHost(OP.WASM_GLOBAL, this[WASM_HANDLE], "get", "")); }
    set value(v) { const [type] = host(OP.WASM_GLOBAL, this[WASM_HANDLE], "type", "").split("\t"); wasmHost(OP.WASM_GLOBAL, this[WASM_HANDLE], "set", toToken(type, v)); }
    valueOf() { return this.value; }
  }
  const wasmBytes = (source) => {
    if (source instanceof ArrayBuffer || ArrayBuffer.isView(source)) return bytesToBinary(toBytes(source));
    throw new TypeError("WebAssembly needs the module's bytes (an ArrayBuffer or a typed array)");
  };
  class Module {
    constructor(bytes) { this[WASM_HANDLE] = wasmHost(OP.WASM_COMPILE, wasmBytes(bytes)); tracked(this, "m", this[WASM_HANDLE]); }
    static _info(m) { return host(OP.WASM_MODULE_INFO, m[WASM_HANDLE]).split("\n").filter(Boolean).map((l) => l.split("\t")); }
    static imports(m) { return Module._info(m).filter((p) => p[0] === "i").map(([, module, name, kind]) => ({ module, name, kind })); }
    static exports(m) { return Module._info(m).filter((p) => p[0] === "e").map(([, name, kind]) => ({ name, kind })); }
    static customSections() { return []; }
  }
  class Instance {
    constructor(module, importObject) {
      if (!(module instanceof Module)) throw new TypeError("An instance needs a WebAssembly.Module");
      const fns = [], link = nextLink++;
      const spec = Module.imports(module).map(({ module: space, name, kind }, i) => {
        const namespace = importObject ? importObject[space] : undefined;
        if (namespace === null || (typeof namespace !== "object" && typeof namespace !== "function")) throw new TypeError("The imports have no module '" + space + "'");
        const v = namespace[name];
        if (kind === "function") {
          if (typeof v !== "function") throw new LinkError("Import " + space + "." + name + " must be a function");
          if (v[WASM_HANDLE] !== undefined) return "h" + v[WASM_HANDLE];
          fns[i] = v;
          return "f";
        }
        if (kind === "global" && (typeof v === "number" || typeof v === "bigint")) return "g" + (typeof v === "bigint" ? "i" + v : String(v));
        const Kind = { memory: Memory, table: Table, global: Global }[kind];
        if (!(v instanceof Kind)) throw new LinkError("Import " + space + "." + name + " must be a WebAssembly." + Kind.name);
        return "h" + v[WASM_HANDLE];
      });
      links.set(link, fns);
      let id;
      try { id = wasmHost(OP.WASM_INSTANTIATE, module[WASM_HANDLE], link, spec.join("\t")); } catch (e) { links.delete(link); throw e; }
      tracked(this, "i", id);
      const exports = Object.create(null);
      for (const line of host(OP.WASM_EXPORTS, id).split("\n").filter(Boolean)) {
        const [name, kind, handle] = line.split("\t");
        exports[name] = kind === "function" ? wasmFunction(+handle) : wasmObject({ memory: Memory, table: Table, global: Global }[kind], +handle);
      }
      this.exports = Object.freeze(exports);
    }
  }
  const later = (fn) => new Promise((resolve, reject) => setTimeout(() => { try { resolve(fn()); } catch (e) { reject(e); } }, 0));
  const WebAssembly = {
    Module, Instance, Memory, Table, Global, CompileError, LinkError, RuntimeError,
    validate(bytes) { return !!host(OP.WASM_VALIDATE, wasmBytes(bytes)); },
    compile(bytes) { return later(() => new Module(bytes)); },
    instantiate(source, imports) {
      return later(() => {
        if (source instanceof Module) return new Instance(source, imports);
        const module = new Module(source);
        return { module, instance: new Instance(module, imports) };
      });
    },
    async compileStreaming(response) { return WebAssembly.compile(await (await response).arrayBuffer()); },
    async instantiateStreaming(response, imports) { return WebAssembly.instantiate(await (await response).arrayBuffer(), imports); },
  };
  Object.defineProperty(WebAssembly, Symbol.toStringTag, { value: "WebAssembly" });
  // Server-sent events, read from a streaming fetch; the connection is made again (after
  // `retry`, with the last event's id) when it ends.
  class EventSource extends EventTarget {
    constructor(url, init) {
      super();
      try { this.url = new URL(String(url), host(OP.LOCATION)).href; } catch (e) { throw new DOMException("'" + url + "' is not a valid address", "SyntaxError"); }
      this.withCredentials = !!(init && init.withCredentials); this.readyState = 0;
      this._retry = 3000; this._lastId = ""; this._timer = 0;
      this._connect();
    }
    _connect() {
      const control = (this._control = new AbortController());
      const headers = { Accept: "text/event-stream", "Cache-Control": "no-cache" };
      if (this._lastId) headers["Last-Event-ID"] = this._lastId;
      fetch(this.url, { headers, credentials: this.withCredentials ? "include" : "same-origin", signal: control.signal, cache: "no-store" }).then(async (response) => {
        if (this.readyState === 2) return;
        if (!response.ok || !/^text\/event-stream/i.test(response.headers.get("content-type") || "")) { this._lost(true); return; }
        this.readyState = 1;
        this.dispatchEvent(new Event("open"));
        const reader = response.body.getReader(), decoder = new TextDecoder();
        let buffer = "", data = [], type = "", id = null;
        const origin = new URL(this.url).origin;
        for (;;) {
          const { value, done } = await reader.read();
          if (done || this.readyState === 2) break;
          buffer += decoder.decode(value, { stream: true });
          for (let at = buffer.search(/\r\n|\r|\n/); at >= 0; at = buffer.search(/\r\n|\r|\n/)) {
            const line = buffer.slice(0, at);
            buffer = buffer.slice(at + (buffer.startsWith("\r\n", at) ? 2 : 1));
            if (line === "") {
              if (id !== null) this._lastId = id;
              if (data.length) this.dispatchEvent(new MessageEvent(type || "message", { data: data.join("\n"), origin, lastEventId: this._lastId }));
              data = []; type = ""; id = null;
            } else if (!line.startsWith(":")) {
              const colon = line.indexOf(":"), field = colon < 0 ? line : line.slice(0, colon);
              let text = colon < 0 ? "" : line.slice(colon + 1);
              if (text.startsWith(" ")) text = text.slice(1);
              if (field === "data") data.push(text);
              else if (field === "event") type = text;
              else if (field === "id" && !text.includes("\0")) id = text;
              else if (field === "retry" && /^\d+$/.test(text)) this._retry = Number(text);
            }
          }
        }
        this._lost(false);
      }, () => this._lost(false));
    }
    // The connection ended: try again later, unless it can't be had at all or was closed.
    _lost(forGood) {
      if (this.readyState === 2) return;
      this.readyState = forGood ? 2 : 0;
      this.dispatchEvent(new Event("error"));
      if (this.readyState === 0) this._timer = setTimeout(() => { if (this.readyState === 0) this._connect(); }, this._retry);
    }
    close() { this.readyState = 2; clearTimeout(this._timer); if (this._control) this._control.abort(); }
  }
  for (const [i, name] of ["CONNECTING", "OPEN", "CLOSED"].entries()) { EventSource[name] = i; EventSource.prototype[name] = i; }
  handlerProps(EventSource.prototype, null, ["open", "message", "error"]);
  // A worker, as its page sees it: a script running on a thread of its own, reached by messages.
  const workers = new Map();
  class Worker extends EventTarget {
    constructor(url, options) {
      super();
      const href = new URL(String(url), document ? document.baseURI : host(OP.LOCATION)).href;
      const blob = blobURLs.get(href);
      if (href.startsWith("blob:") && !blob) throw new DOMException("There is nothing at " + href, "NetworkError");
      try { this._id = host(OP.WORKER_START, href, blob ? utf8Decode(blob._bytes) : null, !!(options && options.type === "module")); }
      catch (e) { throw new DOMException(e.message, "SecurityError"); }
      workers.set(this._id, this);
    }
    postMessage(data) { const text = packed(data); if (workers.has(this._id)) host(OP.WORKER_POST, this._id, text); }
    terminate() { if (workers.delete(this._id)) host(OP.WORKER_STOP, this._id); }
  }
  handlerProps(Worker.prototype, null, ["message", "messageerror", "error"]);
  const workerEvent = (id, kind, data) => {
    const worker = workers.get(id);
    if (!worker) return;
    if (kind === "message") worker.dispatchEvent(new MessageEvent("message", { data: unpacked(data) }));
    else if (worker.dispatchEvent(new ErrorEvent("error", { message: data, cancelable: true }))) host(OP.CONSOLE, "error", "Uncaught (in a worker) " + data);
  };
  const clone = (v, seen) => {
    if (v === null || typeof v !== "object") { if (typeof v === "function" || typeof v === "symbol") throw new DOMException("Could not be cloned", "DataCloneError"); return v; }
    seen = seen || new Map();
    if (seen.has(v)) return seen.get(v);
    let out;
    if (v instanceof Date) return new Date(v.getTime());
    if (v instanceof RegExp) return new RegExp(v.source, v.flags);
    if (v instanceof ArrayBuffer) return v.slice(0);
    if (ArrayBuffer.isView(v)) return new v.constructor(v.buffer.slice(v.byteOffset, v.byteOffset + v.byteLength));
    if (v instanceof Map) { out = new Map(); seen.set(v, out); for (const [k, x] of v) out.set(clone(k, seen), clone(x, seen)); return out; }
    if (v instanceof Set) { out = new Set(); seen.set(v, out); for (const x of v) out.add(clone(x, seen)); return out; }
    if (v instanceof Error) { out = new v.constructor(v.message); out.name = v.name; return out; }
    if (v instanceof CryptoKey) return new CryptoKey(clone(v.algorithm), v.usages, v._raw.slice(), v.extractable);
    out = Array.isArray(v) ? [] : {};
    seen.set(v, out);
    for (const k of Object.keys(v)) out[k] = clone(v[k], seen);
    return out;
  };
  const hex = (n, width) => n.toString(16).padStart(width, "0");
  const unsupported = (what) => () => Promise.reject(new DOMException(what + " is not supported", "NotSupportedError"));
  // Key material never leaves the page's own script world, so a key is its bytes and a note of
  // what it is for.
  class CryptoKey {
    constructor(algorithm, usages, raw, extractable) { this.type = "secret"; this.extractable = !!extractable; this.algorithm = algorithm; this.usages = Array.from(usages || []); this._raw = raw; }
  }
  const algorithmName = (a) => String(typeof a === "string" ? a : a && a.name).toUpperCase();
  const hashName = (h) => { const n = algorithmName(h); if (!/^SHA-(1|256|384|512)$/.test(n)) throw new DOMException("Unrecognized hash " + n, "NotSupportedError"); return n; };
  const promised = (fn) => { try { return Promise.resolve(fn()); } catch (e) { return Promise.reject(e instanceof DOMException || e instanceof TypeError ? e : new DOMException(e.message, "OperationError")); } };
  // What Rust refuses (bad data, a wrong key) is an OperationError, whatever the engine made of it.
  const cryptoHost = (op, a, b, c, d, e) => { try { return host(op, a, b, c, d, e); } catch (err) { throw new DOMException(err && err.message, "OperationError"); } };
  const keyFor = (key, name, usage) => {
    if (!(key instanceof CryptoKey) || key.algorithm.name !== name) throw new DOMException("The key is not a " + name + " key", "InvalidAccessError");
    if (usage && !key.usages.includes(usage)) throw new DOMException("The key may not be used to " + usage, "InvalidAccessError");
    return key;
  };
  const pbkdf2 = (algorithm, key, bits) => {
    if (algorithmName(algorithm) !== "PBKDF2") throw new DOMException("Only PBKDF2 keys can be derived from here", "NotSupportedError");
    keyFor(key, "PBKDF2");
    if (!(bits > 0) || bits % 8) throw new DOMException("The length must be a multiple of 8 bits", "OperationError");
    return binaryToBytes(host(OP.PBKDF2, hashName(algorithm.hash), bytesToBinary(key._raw), bytesToBinary(toBytes(algorithm.salt)), Number(algorithm.iterations), bits / 8));
  };
  const base64url = { encode: (bytes) => btoa(bytesToBinary(bytes)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, ""), decode: (text) => binaryToBytes(atob(String(text).replace(/-/g, "+").replace(/_/g, "/"))) };
  // The secret-key algorithms, with what a key of each needs and is.
  const secretKey = (algorithm, raw, extractable, usages) => {
    const name = algorithmName(algorithm);
    if (name === "AES-GCM") {
      if (raw.length !== 16 && raw.length !== 32) throw new DOMException("AES-GCM keys here are 128 or 256 bits", "DataError");
      return new CryptoKey({ name, length: raw.length * 8 }, usages, raw, extractable);
    }
    if (name === "HMAC") return new CryptoKey({ name, hash: { name: hashName(algorithm.hash) }, length: raw.length * 8 }, usages, raw, extractable);
    if (name === "PBKDF2") return new CryptoKey({ name }, usages, raw, false);
    throw new DOMException(name + " keys are not supported here", "NotSupportedError");
  };
  const jwkAlg = (key) => (key.algorithm.name === "AES-GCM" ? "A" + key.algorithm.length + "GCM" : "HS" + key.algorithm.hash.name.slice(4));
  const aesGcm = (encrypt, algorithm, key, data) => {
    keyFor(key, "AES-GCM", encrypt ? "encrypt" : "decrypt");
    if (algorithm.tagLength !== undefined && algorithm.tagLength !== 128) throw new DOMException("AES-GCM here uses a 128-bit tag", "NotSupportedError");
    return binaryToBytes(cryptoHost(OP.AES_GCM, encrypt, bytesToBinary(key._raw), bytesToBinary(toBytes(algorithm.iv)),
      bytesToBinary(algorithm.additionalData === undefined ? new Uint8Array(0) : toBytes(algorithm.additionalData)), bytesToBinary(toBytes(data)))).buffer;
  };
  const hmac = (key, data) => binaryToBytes(cryptoHost(OP.HMAC, key.algorithm.hash.name, bytesToBinary(key._raw), bytesToBinary(toBytes(data))));
  const crypto = {
    getRandomValues(array) {
      if (!ArrayBuffer.isView(array) || array instanceof Float32Array || array instanceof Float64Array) throw new TypeError("getRandomValues needs an integer typed array");
      if (array.byteLength > 65536) throw new DOMException("At most 65536 bytes at a time", "QuotaExceededError");
      new Uint8Array(array.buffer, array.byteOffset, array.byteLength).set(binaryToBytes(host(OP.RANDOM, array.byteLength)));
      return array;
    },
    randomUUID() {
      const b = binaryToBytes(host(OP.RANDOM, 16));
      b[6] = (b[6] & 15) | 64; b[8] = (b[8] & 63) | 128;
      const h = Array.from(b, (x) => hex(x, 2)).join("");
      return h.slice(0, 8) + "-" + h.slice(8, 12) + "-" + h.slice(12, 16) + "-" + h.slice(16, 20) + "-" + h.slice(20);
    },
    subtle: {
      digest(algorithm, data) {
        try { return Promise.resolve(binaryToBytes(host(OP.DIGEST, typeof algorithm === "string" ? algorithm : algorithm.name, bytesToBinary(toBytes(data)))).buffer); }
        catch (e) { return Promise.reject(new DOMException(e.message, "NotSupportedError")); }
      },
      // Secret keys only: AES-GCM, HMAC and PBKDF2. The work is ring's.
      importKey(format, data, algorithm, extractable, usages) {
        return promised(() => {
          if (format === "raw") return secretKey(algorithm, toBytes(data).slice(), extractable, usages);
          if (format === "jwk") {
            if (!data || data.kty !== "oct" || typeof data.k !== "string") throw new DOMException("Only secret (oct) JSON web keys can be imported here", "DataError");
            return secretKey(algorithm, base64url.decode(data.k), extractable, usages);
          }
          throw new DOMException("Keys in " + format + " form cannot be imported here", "NotSupportedError");
        });
      },
      exportKey(format, key) {
        return promised(() => {
          if (!(key instanceof CryptoKey)) throw new TypeError("exportKey needs a CryptoKey");
          if (!key.extractable) throw new DOMException("The key cannot be exported", "InvalidAccessError");
          if (format === "raw") return key._raw.slice().buffer;
          if (format === "jwk") return { kty: "oct", k: base64url.encode(key._raw), alg: jwkAlg(key), ext: true, key_ops: key.usages.slice() };
          throw new DOMException("Keys cannot be exported as " + format + " here", "NotSupportedError");
        });
      },
      generateKey(algorithm, extractable, usages) {
        return promised(() => {
          const name = algorithmName(algorithm);
          const bits = name === "HMAC" ? Number(algorithm.length) || { "SHA-1": 512, "SHA-256": 512, "SHA-384": 1024, "SHA-512": 1024 }[hashName(algorithm.hash)] : Number(algorithm.length);
          if (name !== "AES-GCM" && name !== "HMAC") throw new DOMException(name + " keys cannot be made here", "NotSupportedError");
          return secretKey(algorithm, binaryToBytes(host(OP.RANDOM, Math.ceil(bits / 8))), extractable, usages);
        });
      },
      encrypt(algorithm, key, data) { return promised(() => { if (algorithmName(algorithm) !== "AES-GCM") throw new DOMException("Only AES-GCM encryption is supported here", "NotSupportedError"); return aesGcm(true, algorithm, key, data); }); },
      decrypt(algorithm, key, data) { return promised(() => { if (algorithmName(algorithm) !== "AES-GCM") throw new DOMException("Only AES-GCM encryption is supported here", "NotSupportedError"); return aesGcm(false, algorithm, key, data); }); },
      sign(algorithm, key, data) { return promised(() => { keyFor(key, "HMAC", "sign"); return hmac(key, data).buffer; }); },
      verify(algorithm, key, signature, data) {
        return promised(() => {
          keyFor(key, "HMAC", "verify");
          const want = hmac(key, data), got = toBytes(signature);
          let differ = want.length ^ got.length;
          for (let i = 0; i < want.length; i++) differ |= want[i] ^ (got[i] || 0);
          return differ === 0;
        });
      },
      deriveBits(algorithm, key, length) { return promised(() => pbkdf2(algorithm, key, length).buffer); },
      deriveKey(algorithm, key, derived, extractable, usages) {
        return promised(() => {
          const name = algorithmName(derived);
          const bits = name === "HMAC" ? Number(derived.length) || 512 : Number(derived.length);
          return secretKey(derived, pbkdf2(algorithm, key, bits), extractable, usages);
        });
      },
      wrapKey: unsupported("crypto.subtle.wrapKey"), unwrapKey: unsupported("crypto.subtle.unwrapKey"),
    },
  };
  class MessagePort extends EventTarget {
    constructor() { super(); this._other = null; this.onmessage = null; }
    postMessage(data) {
      const other = this._other;
      if (!other) return;
      const copy = clone(data);
      setTimeout(() => {
        const ev = new MessageEvent("message", { data: copy });
        if (typeof other.onmessage === "function") guarded(other.onmessage, other, [ev]);
        other.dispatchEvent(ev);
      }, 0);
    }
    start() {} close() { this._other = null; }
  }
  class MessageChannel {
    constructor() { this.port1 = new MessagePort(); this.port2 = new MessagePort(); this.port1._other = this.port2; this.port2._other = this.port1; }
  }

  // ---- bytes, blobs, forms -------------------------------------------------------------------
  // Bodies made of bytes cross to Rust and back as strings with one character per byte.
  const bytesToBinary = (bytes) => {
    let out = "";
    for (let i = 0; i < bytes.length; i += 8192) out += String.fromCharCode.apply(null, bytes.subarray(i, i + 8192));
    return out;
  };
  const binaryToBytes = (text) => {
    const out = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i++) out[i] = text.charCodeAt(i);
    return out;
  };
  const toBytes = (part) => {
    if (part instanceof Blob) return part._bytes;
    if (part instanceof ArrayBuffer) return new Uint8Array(part);
    if (ArrayBuffer.isView(part)) return new Uint8Array(part.buffer, part.byteOffset, part.byteLength);
    return utf8Encode(String(part));
  };
  const concat = (chunks) => {
    let size = 0;
    for (const c of chunks) size += c.length;
    const out = new Uint8Array(size);
    let at = 0;
    for (const c of chunks) { out.set(c, at); at += c.length; }
    return out;
  };
  class Blob {
    constructor(parts, options) {
      this._bytes = concat((parts || []).map(toBytes));
      this.type = options && options.type ? String(options.type).toLowerCase() : "";
    }
    get size() { return this._bytes.length; }
    text() { return Promise.resolve(utf8Decode(this._bytes)); }
    arrayBuffer() { return Promise.resolve(this._bytes.slice().buffer); }
    bytes() { return Promise.resolve(this._bytes.slice()); }
    slice(start, end, type) { const b = new Blob([this._bytes.slice(start, end)], { type: type || "" }); return b; }
    stream() { return streamOf(this._bytes); }
  }
  class File extends Blob {
    constructor(parts, name, options) { super(parts, options); this.name = String(name); this.lastModified = (options && options.lastModified) || Date.now(); }
  }
  class FileReader extends EventTarget {
    constructor() { super(); this.readyState = 0; this.result = null; this.error = null; }
    _finish(result) {
      setTimeout(() => {
        this.readyState = 2; this.result = result;
        for (const type of ["load", "loadend"]) { const ev = new ProgressEvent(type); if (typeof this["on" + type] === "function") guarded(this["on" + type], this, [ev]); this.dispatchEvent(ev); }
      }, 0);
    }
    readAsText(blob) { this.readyState = 1; this._finish(utf8Decode(blob._bytes)); }
    readAsArrayBuffer(blob) { this.readyState = 1; this._finish(blob._bytes.slice().buffer); }
    readAsDataURL(blob) { this.readyState = 1; this._finish("data:" + (blob.type || "application/octet-stream") + ";base64," + btoa(bytesToBinary(blob._bytes))); }
    readAsBinaryString(blob) { this.readyState = 1; this._finish(bytesToBinary(blob._bytes)); }
    abort() {}
  }
  class FormData {
    constructor(form) {
      this._list = [];
      if (!form) return;
      for (const el of form.elements) {
        const name = el.getAttribute("name");
        if (!name || el.disabled || el.closest("fieldset[disabled]")) continue;
        const kind = el.localName === "input" ? el.type : el.localName;
        if (kind === "checkbox" || kind === "radio") { if (el.checked) this._list.push([name, el.getAttribute("value") === null ? "on" : el.value]); }
        else if (kind === "select") { for (const o of el.selectedOptions) this._list.push([name, o.value]); }
        else if (kind === "input" || kind === "textarea" || !/^(button|submit|reset|image|file|fieldset|output)$/.test(kind)) this._list.push([name, el.value]);
      }
    }
    append(name, value, filename) { this._list.push([String(name), value instanceof Blob ? (value instanceof File ? value : new File([value], filename || "blob", { type: value.type })) : String(value)]); }
    set(name, value, filename) { this.delete(name); this.append(name, value, filename); }
    get(name) { const p = this._list.find((x) => x[0] === name); return p ? p[1] : null; }
    getAll(name) { return this._list.filter((x) => x[0] === name).map((x) => x[1]); }
    has(name) { return this._list.some((x) => x[0] === name); }
    delete(name) { this._list = this._list.filter((x) => x[0] !== name); }
    forEach(f, self) { for (const [k, v] of this._list) f.call(self, v, k, this); }
    keys() { return this._list.map((p) => p[0])[Symbol.iterator](); }
    values() { return this._list.map((p) => p[1])[Symbol.iterator](); }
    entries() { return this._list.map((p) => [p[0], p[1]])[Symbol.iterator](); }
    [Symbol.iterator]() { return this.entries(); }
  }

  // ---- streams (just enough to hand a body over in one piece) -------------------------------
  class ReadableStream {
    constructor(source) {
      this._chunks = []; this._closed = false; this._waiting = null; this.locked = false; this._error = null;
      const controller = {
        enqueue: (chunk) => { if (this._waiting) { const w = this._waiting; this._waiting = null; w.resolve({ value: chunk, done: false }); } else this._chunks.push(chunk); },
        close: () => { this._closed = true; if (this._waiting) { const w = this._waiting; this._waiting = null; w.resolve({ value: undefined, done: true }); } },
        error: (e) => { this._error = e; this._closed = true; if (this._waiting) { const w = this._waiting; this._waiting = null; w.reject(e); } },
        desiredSize: 1,
      };
      this._source = source || {};
      this._controller = controller;
      if (this._source.start) guarded(this._source.start, this._source, [controller]);
    }
    getReader() {
      if (this.locked) throw new TypeError("The stream is locked");
      this.locked = true;
      const stream = this;
      let release;
      const closed = new Promise((r) => { release = r; });
      return {
        closed,
        read() {
          if (stream._chunks.length) return Promise.resolve({ value: stream._chunks.shift(), done: false });
          if (stream._error) return Promise.reject(stream._error);
          if (stream._closed) { release(); return Promise.resolve({ value: undefined, done: true }); }
          const p = new Promise((resolve, reject) => { stream._waiting = { resolve, reject }; });
          if (stream._source.pull) guarded(stream._source.pull, stream._source, [stream._controller]);
          return p;
        },
        releaseLock() { stream.locked = false; },
        cancel(reason) { stream._chunks = []; stream._closed = true; if (stream._source.cancel) guarded(stream._source.cancel, stream._source, [reason]); release(); return Promise.resolve(); },
      };
    }
    cancel(reason) { return this.getReader().cancel(reason); }
    tee() {
      const reader = this.getReader(), outs = [null, null];
      const make = (i) => new ReadableStream({ start(c) { outs[i] = c; } });
      const a = make(0), b = make(1);
      const pump = () => reader.read().then(({ value, done }) => { if (done) { outs[0].close(); outs[1].close(); } else { outs[0].enqueue(value); outs[1].enqueue(value); pump(); } });
      pump();
      return [a, b];
    }
    // (A failure reaches whoever reads `transform.readable`; the pump itself has nobody to tell.)
    pipeThrough(transform) { const reader = this.getReader(), w = transform.writable.getWriter(); const pump = () => reader.read().then(({ value, done }) => (done ? w.close() : w.write(value).then(pump))); pump().catch(() => {}); return transform.readable; }
    async *[Symbol.asyncIterator]() { const reader = this.getReader(); for (;;) { const { value, done } = await reader.read(); if (done) return; yield value; } }
  }
  const streamOf = (bytes) => new ReadableStream({ start(c) { if (bytes.length) c.enqueue(bytes); c.close(); } });
  ReadableStream.prototype.pipeTo = function (destination) {
    const reader = this.getReader(), writer = destination.getWriter();
    const pump = () => reader.read().then(({ value, done }) => (done ? writer.close() : writer.write(value).then(pump)), (e) => { writer.abort(e); throw e; });
    return pump().then(() => undefined);
  };
  ReadableStream.from = (iterable) => {
    const it = (iterable[Symbol.asyncIterator] || iterable[Symbol.iterator]).call(iterable);
    return new ReadableStream({ async pull(c) { const { value, done } = await it.next(); if (done) c.close(); else c.enqueue(value); } });
  };
  // A writable stream over a sink ({ write(chunk), close(), abort(reason) }); writes are taken
  // one after another.
  class WritableStream {
    constructor(sink) {
      this._sink = sink || {}; this.locked = false; this._queue = Promise.resolve(); this._state = "writable";
      this._controller = { error: (e) => { this._state = "errored"; this._error = e; }, signal: new AbortController().signal };
      if (this._sink.start) guarded(this._sink.start, this._sink, [this._controller]);
    }
    getWriter() {
      if (this.locked) throw new TypeError("The stream is locked");
      this.locked = true;
      const stream = this;
      let closed;
      const closedPromise = new Promise((resolve, reject) => { closed = { resolve, reject }; });
      closedPromise.catch(() => {});
      const step = (fn) => (stream._queue = stream._queue.then(() => {
        if (stream._state === "errored") throw stream._error;
        return fn();
      }));
      return {
        get desiredSize() { return stream._state === "writable" ? 1 : 0; },
        ready: Promise.resolve(),
        closed: closedPromise,
        write(chunk) { if (stream._state !== "writable") return Promise.reject(new TypeError("The stream is not writable")); return step(() => stream._sink.write && stream._sink.write(chunk, stream._controller)); },
        close() { const done = step(() => { stream._state = "closed"; return stream._sink.close && stream._sink.close(); }); done.then(closed.resolve, closed.reject); return done; },
        abort(reason) { stream._state = "errored"; stream._error = reason; closed.reject(reason); return Promise.resolve(stream._sink.abort && stream._sink.abort(reason)); },
        releaseLock() { stream.locked = false; },
      };
    }
    close() { return this.getWriter().close(); }
    abort(reason) { return this.getWriter().abort(reason); }
  }
  // A transform: what is written to `writable` comes out of `readable`, changed by
  // `transform(chunk, controller)`; `flush(controller)` runs at the end.
  class TransformStream {
    constructor(transformer) {
      transformer = transformer || {};
      let out;
      this.readable = new ReadableStream({ start(c) { out = c; } });
      const controller = { enqueue: (chunk) => out.enqueue(chunk), error: (e) => out.error(e), terminate: () => out.close(), desiredSize: 1 };
      if (transformer.start) guarded(transformer.start, transformer, [controller]);
      this.writable = new WritableStream({
        write: async (chunk) => { try { if (transformer.transform) await transformer.transform(chunk, controller); else controller.enqueue(chunk); } catch (e) { out.error(e); throw e; } },
        close: async () => { try { if (transformer.flush) await transformer.flush(controller); out.close(); } catch (e) { out.error(e); throw e; } },
        abort: (reason) => out.error(reason),
      });
    }
  }
  // Compression: the whole stream is gathered, then (de)compressed at once by Rust.
  const compressionStream = (compress) => function (format) {
    format = String(format);
    if (!["gzip", "deflate", "deflate-raw"].includes(format)) throw new TypeError("Unsupported compression format '" + format + "'");
    const chunks = [];
    return new TransformStream({
      transform(chunk) { if (!(chunk instanceof ArrayBuffer || ArrayBuffer.isView(chunk))) throw new TypeError("Only bytes can be (de)compressed"); chunks.push(new Uint8Array(toBytes(chunk))); },
      flush(controller) {
        let out;
        try { out = binaryToBytes(host(OP.COMPRESS, format, compress, bytesToBinary(concat(chunks)))); } catch (e) { throw new TypeError(e.message); }
        if (out.length) controller.enqueue(out);
      },
    });
  };
  const CompressionStream = compressionStream(true), DecompressionStream = compressionStream(false);
  class TextDecoderStream extends TransformStream {
    constructor(label, options) { const decoder = new TextDecoder(label, options); super({ transform(chunk, c) { const t = decoder.decode(chunk, { stream: true }); if (t) c.enqueue(t); }, flush(c) { const t = decoder.decode(); if (t) c.enqueue(t); } }); this.encoding = decoder.encoding; }
  }
  class TextEncoderStream extends TransformStream {
    constructor() { const encoder = new TextEncoder(); super({ transform(chunk, c) { c.enqueue(encoder.encode(String(chunk))); } }); this.encoding = "utf-8"; }
  }

  // ---- fetch --------------------------------------------------------------------------------
  class Headers {
    constructor(init) {
      this._map = new Map();
      if (init instanceof Headers) for (const [k, v] of init._map) this._map.set(k, v);
      else if (Array.isArray(init)) for (const [k, v] of init) this.append(k, v);
      else if (init && typeof init === "object") for (const k of Object.keys(init)) this.append(k, init[k]);
    }
    append(name, value) { name = String(name).toLowerCase(); const cur = this._map.get(name); this._map.set(name, cur === undefined ? String(value).trim() : cur + ", " + String(value).trim()); }
    set(name, value) { this._map.set(String(name).toLowerCase(), String(value).trim()); }
    get(name) { const v = this._map.get(String(name).toLowerCase()); return v === undefined ? null : v; }
    has(name) { return this._map.has(String(name).toLowerCase()); }
    delete(name) { this._map.delete(String(name).toLowerCase()); }
    getSetCookie() { return []; }
    forEach(f, self) { for (const [k, v] of this.entries()) f.call(self, v, k, this); }
    keys() { return Array.from(this._map.keys()).sort()[Symbol.iterator](); }
    values() { return Array.from(this._map.keys()).sort().map((k) => this._map.get(k))[Symbol.iterator](); }
    entries() { return Array.from(this._map.keys()).sort().map((k) => [k, this._map.get(k)])[Symbol.iterator](); }
    [Symbol.iterator]() { return this.entries(); }
  }
  // What a request or response body is made from: [bytes, content type or null].
  const extractBody = (body) => {
    if (body === null || body === undefined) return [null, null];
    if (typeof body === "string") return [utf8Encode(body), "text/plain;charset=UTF-8"];
    if (body instanceof URLSearchParams) return [utf8Encode(body.toString()), "application/x-www-form-urlencoded;charset=UTF-8"];
    if (body instanceof Blob) return [body._bytes, body.type || null];
    if (body instanceof FormData) {
      const boundary = "----LinealFormBoundary" + Math.random().toString(36).slice(2) + Date.now().toString(36);
      const parts = [], quote = (s) => String(s).replace(/\r?\n/g, "%0D%0A").replace(/"/g, "%22");
      for (const [name, value] of body._list) {
        if (value instanceof Blob) {
          parts.push(utf8Encode("--" + boundary + '\r\nContent-Disposition: form-data; name="' + quote(name) + '"; filename="' + quote(value.name) + '"\r\nContent-Type: ' + (value.type || "application/octet-stream") + "\r\n\r\n"), value._bytes, utf8Encode("\r\n"));
        } else parts.push(utf8Encode("--" + boundary + '\r\nContent-Disposition: form-data; name="' + quote(name) + '"\r\n\r\n' + value + "\r\n"));
      }
      parts.push(utf8Encode("--" + boundary + "--\r\n"));
      return [concat(parts), "multipart/form-data; boundary=" + boundary];
    }
    if (body instanceof ArrayBuffer || ArrayBuffer.isView(body)) return [toBytes(body).slice(), null];
    if (body instanceof ReadableStream) throw new TypeError("Streaming request bodies are not supported");
    return [utf8Encode(String(body)), "text/plain;charset=UTF-8"];
  };
  // Lets Rust drop a response body nobody read once the response object is gone.
  const unread = typeof FinalizationRegistry === "function" ? new FinalizationRegistry((id) => host(OP.FETCH_ABORT, id)) : null;
  const bodyMethods = {
    // The bytes, taken from wherever they still are. Can be had once.
    _take() {
      if (this.bodyUsed) return Promise.reject(new TypeError("The body has already been read"));
      this.bodyUsed = true;
      if (this._bytes === undefined && this._id !== undefined) { this._bytes = binaryToBytes(host(OP.FETCH_BYTES, this._id)); this._id = undefined; }
      // A body made from a stream is read to its end first.
      if (this._source) {
        const reader = this._source.getReader(), parts = [];
        const more = () => reader.read().then(({ value, done }) => { if (done) return concat(parts); parts.push(typeof value === "string" ? utf8Encode(value) : new Uint8Array(toBytes(value))); return more(); });
        return more();
      }
      return Promise.resolve(this._bytes || new Uint8Array(0));
    },
    text() {
      // Straight from Rust as text when the body hasn't been pulled into script memory yet.
      if (!this.bodyUsed && this._bytes === undefined && this._id !== undefined) { this.bodyUsed = true; const id = this._id; this._id = undefined; return Promise.resolve(host(OP.FETCH_TEXT, id)); }
      return this._take().then(utf8Decode);
    },
    json() { return this.text().then(JSON.parse); },
    arrayBuffer() { return this._take().then((b) => b.slice().buffer); },
    bytes() { return this._take().then((b) => b.slice()); },
    blob() { return this._take().then((b) => new Blob([b], { type: this.headers.get("content-type") || "" })); },
    formData() {
      return this.text().then((text) => {
        const form = new FormData();
        for (const [k, v] of new URLSearchParams(text)) form.append(k, v);
        return form;
      });
    },
  };
  const bodyGetter = { configurable: true, get() {
    if (this._source) return this._source;
    if (this._bytes === undefined && this._id === undefined) return null;
    if (!this._stream) { const self = this; this._stream = new ReadableStream({ start(c) { self._take().then((b) => { if (b.length) c.enqueue(b); c.close(); }, (e) => c.error(e)); } }); }
    return this._stream;
  } };
  class Response {
    constructor(body, init) {
      init = init || {};
      this.status = init.status === undefined ? 200 : init.status;
      this.statusText = init.statusText === undefined ? "" : String(init.statusText);
      this.headers = new Headers(init.headers);
      this.type = "default"; this.url = ""; this.redirected = false; this.bodyUsed = false;
      if (body instanceof ReadableStream) this._source = body;
      const [bytes, type] = this._source ? [null, null] : extractBody(body);
      if (bytes) this._bytes = bytes;
      if (type && !this.headers.has("content-type")) this.headers.set("content-type", type);
    }
    get ok() { return this.status >= 200 && this.status < 300; }
    clone() {
      if (this.bodyUsed) throw new TypeError("The body has already been read");
      if (this._bytes === undefined && this._id !== undefined) { this._bytes = binaryToBytes(host(OP.FETCH_BYTES, this._id)); this._id = undefined; }
      let body = this._bytes === undefined ? null : this._bytes.slice();
      if (this._source) { const [mine, theirs] = this._source.tee(); this._source = mine; body = theirs; }
      const copy = new Response(body, { status: this.status, statusText: this.statusText, headers: this.headers });
      copy.type = this.type; copy.url = this.url; copy.redirected = this.redirected;
      return copy;
    }
    static error() { const r = new Response(null, { status: 0 }); r.type = "error"; return r; }
    static redirect(url, status) { return new Response(null, { status: status || 302, headers: { location: String(url) } }); }
    static json(data, init) { const r = new Response(JSON.stringify(data), init); if (!(init && init.headers && new Headers(init.headers).has("content-type"))) r.headers.set("content-type", "application/json"); return r; }
  }
  define(Response.prototype, bodyMethods);
  Object.defineProperty(Response.prototype, "body", bodyGetter);
  class Request {
    constructor(input, init) {
      init = init || {};
      const from = input instanceof Request ? input : null;
      const parts = parseURL(from ? from.url : String(input), host(OP.LOCATION));
      if (!parts) throw new TypeError("Invalid URL: " + input);
      this.url = parts[0];
      this.method = String(init.method || (from ? from.method : "GET")).toUpperCase();
      this.headers = new Headers(init.headers || (from ? from.headers : undefined));
      this.credentials = init.credentials || (from ? from.credentials : "same-origin");
      this.mode = init.mode || (from ? from.mode : "cors");
      this.cache = init.cache || (from ? from.cache : "default");
      this.redirect = init.redirect || (from ? from.redirect : "follow");
      this.referrer = "about:client"; this.referrerPolicy = init.referrerPolicy || ""; this.integrity = init.integrity || ""; this.keepalive = !!init.keepalive;
      this.signal = init.signal || (from ? from.signal : null) || new AbortController().signal;
      this.destination = ""; this.bodyUsed = false;
      const [bytes, type] = init.body !== undefined && init.body !== null ? extractBody(init.body) : [from && from._bytes ? from._bytes : null, null];
      if (bytes && (this.method === "GET" || this.method === "HEAD")) throw new TypeError("A GET or HEAD request cannot have a body");
      if (bytes) this._bytes = bytes;
      if (type && !this.headers.has("content-type")) this.headers.set("content-type", type);
    }
    clone() { return new Request(this); }
  }
  define(Request.prototype, bodyMethods);
  Object.defineProperty(Request.prototype, "body", bodyGetter);

  const fetching = new Map(); // id -> { resolve, reject, request, stop }
  const fetch = (input, init) => new Promise((resolve, reject) => {
    const request = new Request(input, init), signal = request.signal;
    if (signal.aborted) { reject(signal.reason); return; }
    const head = Array.from(request.headers._map, ([k, v]) => k + ": " + v.replace(/[\r\n]/g, " ")).join("\n");
    const body = request._bytes ? bytesToBinary(request._bytes) : null;
    const id = host(OP.FETCH_START, request.method, request.url, head, body, true, request.credentials, request.mode);
    host(OP.CONSOLE, "debug", "fetch " + request.method + " " + request.url);
    const stop = () => { if (fetching.delete(id)) { host(OP.FETCH_ABORT, id); reject(signal.reason); } };
    signal.addEventListener("abort", stop, { once: true });
    fetching.set(id, { resolve, reject, request, stop });
  });
  const streaming = new Map(); // fetch id -> the controller of its body's stream
  const fetchChunk = (id, data) => { const c = streaming.get(id); if (c) c.enqueue(binaryToBytes(data)); };
  const fetchEnd = (id, error) => {
    const c = streaming.get(id);
    if (!c) return;
    streaming.delete(id);
    if (error === null) c.close(); else c.error(new TypeError("The connection broke off: " + error));
  };
  const fetched = (id) => {
    const waiting = fetching.get(id);
    if (!waiting) { host(OP.FETCH_ABORT, id); return; }
    fetching.delete(id);
    waiting.request.signal.removeEventListener("abort", waiting.stop);
    const head = host(OP.FETCH_HEAD, id).split("\n");
    host(OP.CONSOLE, "debug", "fetch answered: " + (head[0] === "ok" ? head[1] : "failed, " + head.slice(1).join(" ")) + " " + waiting.request.url);
    if (head[0] !== "ok") { host(OP.FETCH_ABORT, id); waiting.reject(new TypeError("Failed to fetch: " + head.slice(1).join(" "))); return; }
    const response = new Response(null, { status: Number(head[1]), statusText: head[2] });
    response.url = head[3];
    response.redirected = head[3] !== waiting.request.url;
    response.type = head[4] === "1" ? "opaque" : parseURL(head[3])[8] === global.origin ? "basic" : "cors";
    for (const line of head.slice(5)) { const i = line.indexOf(": "); if (i > 0) response.headers.append(line.slice(0, i), line.slice(i + 2)); }
    if (head[4] === "s") {
      // A stream (server-sent events, lines of JSON): its body comes as it arrives.
      host(OP.FETCH_TEXT, id); // (lets go of the head)
      response._source = new ReadableStream({ start(c) { streaming.set(id, c); }, cancel() { streaming.delete(id); host(OP.FETCH_ABORT, id); } });
      waiting.request.signal.addEventListener("abort", () => {
        const c = streaming.get(id);
        if (c) { streaming.delete(id); c.error(new DOMException("The operation was aborted", "AbortError")); host(OP.FETCH_ABORT, id); }
      }, { once: true });
    } else if (head[4] !== "1" && waiting.request.method !== "HEAD") { response._id = id; if (unread) unread.register(response, id); } else host(OP.FETCH_ABORT, id);
    waiting.resolve(response);
  };

  class XMLHttpRequestUpload extends EventTarget {}
  class XMLHttpRequest extends EventTarget {
    constructor() {
      super();
      this.readyState = 0; this.status = 0; this.statusText = ""; this.responseType = ""; this.responseURL = ""; this.timeout = 0; this.withCredentials = false;
      this.upload = new XMLHttpRequestUpload();
      this._headers = new Headers(); this._response = null; this._text = ""; this._value = null; this._controller = null; this._sent = false;
    }
    _fire(type) { const n = this._text.length; this.dispatchEvent(type === "readystatechange" ? new Event(type) : new ProgressEvent(type, { lengthComputable: true, loaded: n, total: n })); }
    _state(n) { this.readyState = n; this._fire("readystatechange"); }
    open(method, url, async) {
      if (async === false) throw new DOMException("Synchronous XMLHttpRequest is not supported", "NotSupportedError");
      const parts = parseURL(String(url), host(OP.LOCATION));
      if (!parts) throw new DOMException("Invalid URL", "SyntaxError");
      this._method = String(method).toUpperCase(); this._url = parts[0]; this._headers = new Headers(); this._sent = false;
      this.status = 0; this.statusText = ""; this._response = null; this._text = ""; this._value = null;
      this._state(1);
    }
    setRequestHeader(name, value) { if (this.readyState !== 1 || this._sent) throw new DOMException("The request is not open", "InvalidStateError"); this._headers.append(name, value); }
    send(body) {
      if (this.readyState !== 1 || this._sent) throw new DOMException("The request is not open", "InvalidStateError");
      this._sent = true;
      const controller = (this._controller = new AbortController());
      let timer = 0;
      if (this.timeout > 0) timer = setTimeout(() => { this._timedOut = true; controller.abort(); }, this.timeout);
      const done = (type) => { clearTimeout(timer); this._controller = null; this._state(4); this._fire(type); this._fire("loadend"); };
      this._fire("loadstart");
      fetch(this._url, { method: this._method, headers: this._headers, body: body === undefined || this._method === "GET" || this._method === "HEAD" ? null : body, credentials: this.withCredentials ? "include" : "same-origin", signal: controller.signal })
        .then((response) => {
          this._response = response; this.status = response.status; this.statusText = response.statusText; this.responseURL = response.url;
          this._state(2);
          return response.arrayBuffer();
        })
        .then((buffer) => {
          const bytes = new Uint8Array(buffer);
          this._text = this.responseType === "" || this.responseType === "text" || this.responseType === "json" ? utf8Decode(bytes) : "";
          if (this.responseType === "arraybuffer") this._value = buffer;
          else if (this.responseType === "blob") this._value = new Blob([bytes], { type: this._response.headers.get("content-type") || "" });
          else if (this.responseType === "json") { try { this._value = JSON.parse(this._text); } catch (e) { this._value = null; } }
          this._state(3);
          done("load");
        })
        .catch(() => { this.status = 0; this.statusText = ""; done(this._timedOut ? "timeout" : this._aborted ? "abort" : "error"); });
    }
    abort() { if (this._controller) { this._aborted = true; this._controller.abort(); } }
    get responseText() { if (this.responseType !== "" && this.responseType !== "text") throw new DOMException("responseText is only available for text responses", "InvalidStateError"); return this._text; }
    get response() { return this.responseType === "" || this.responseType === "text" ? this._text : this._value; }
    get responseXML() { return null; }
    getResponseHeader(name) { return this._response ? this._response.headers.get(name) : null; }
    getAllResponseHeaders() { return this._response ? Array.from(this._response.headers, ([k, v]) => k + ": " + v + "\r\n").join("") : ""; }
    overrideMimeType() {}
  }
  for (const [k, v] of Object.entries({ UNSENT: 0, OPENED: 1, HEADERS_RECEIVED: 2, LOADING: 3, DONE: 4 })) { XMLHttpRequest[k] = v; XMLHttpRequest.prototype[k] = v; }
  for (const cls of [XMLHttpRequest, XMLHttpRequestUpload]) {
    for (const name of ["readystatechange", "load", "error", "abort", "timeout", "loadstart", "loadend", "progress"]) {
      const key = Symbol(name);
      Object.defineProperty(cls.prototype, "on" + name, {
        configurable: true,
        get() { return this[key] || null; },
        set(fn) { if (this[key]) this.removeEventListener(name, this[key]); this[key] = typeof fn === "function" ? fn : null; if (this[key]) this.addEventListener(name, this[key]); },
      });
    }
  }
  navigator.sendBeacon = (url, data) => { fetch(url, { method: "POST", body: data === undefined ? null : data, credentials: "include", keepalive: true }).catch(() => {}); return true; };
  Object.defineProperty(Document.prototype, "cookie", { configurable: true, get() { return host(OP.COOKIE_GET); }, set(v) { host(OP.COOKIE_SET, String(v)); } });

  // ---- smaller things pages reach for ---------------------------------------------------------
  // Locks: one holder per name at a time, within this page (there are no other tabs to exclude).
  const lockQueues = new Map();
  navigator.locks = {
    request(name, options, callback) {
      if (typeof options === "function") { callback = options; options = {}; }
      const lock = { name: String(name), mode: (options && options.mode) || "exclusive" };
      const held = lockQueues.get(lock.name);
      if (held && options && options.ifAvailable) return Promise.resolve().then(() => callback(null));
      const run = (held || Promise.resolve()).then(() => callback(lock));
      const tail = run.then(() => {}, () => {}).then(() => { if (lockQueues.get(lock.name) === tail) lockQueues.delete(lock.name); });
      lockQueues.set(lock.name, tail);
      return run;
    },
    query() { return Promise.resolve({ held: [], pending: [] }); },
  };
  navigator.storage = {
    estimate() { return Promise.resolve({ usage: 0, quota: 1024 * 1024 * 1024 }); },
    persist() { return Promise.resolve(false) ; },
    persisted() { return Promise.resolve(false); },
    getDirectory() { return Promise.reject(new DOMException("No file system access", "SecurityError")); },
  };
  // Channels reach the other channels of the same name in this page.
  const channels = new Map();
  class BroadcastChannel extends EventTarget {
    constructor(name) { super(); this.name = String(name); this.onmessage = null; this.onmessageerror = null; this._open = true; (channels.get(this.name) || channels.set(this.name, new Set()).get(this.name)).add(this); }
    postMessage(data) {
      if (!this._open) throw new DOMException("The channel is closed", "InvalidStateError");
      const copy = clone(data);
      for (const other of channels.get(this.name) || []) {
        if (other === this) continue;
        setTimeout(() => { if (!other._open) return; const ev = new MessageEvent("message", { data: clone(copy), origin: global.origin }); if (typeof other.onmessage === "function") guarded(other.onmessage, other, [ev]); other.dispatchEvent(ev); }, 0);
      }
    }
    close() { this._open = false; const set = channels.get(this.name); if (set) set.delete(this); }
  }
  class Notification extends EventTarget {
    constructor() { super(); throw new TypeError("Notifications are not available"); }
    static get permission() { return "denied"; }
    static requestPermission(callback) { if (typeof callback === "function") callback("denied"); return Promise.resolve("denied"); }
  }
  // Images are not drawn, so one "loads" at once: code waiting for it can go on.
  const Image = function Image(width, height) {
    const img = document.createElement("img");
    if (width !== undefined) img.setAttribute("width", width);
    if (height !== undefined) img.setAttribute("height", height);
    return img;
  };
  Image.prototype = exported.HTMLImageElement.prototype;
  Object.defineProperty(exported.HTMLImageElement.prototype, "src", {
    configurable: true, enumerable: true,
    get() { const v = this.getAttribute("src"); if (v === null) return ""; const u = parseURL(v, host(OP.LOCATION)); return u ? u[0] : v; },
    set(v) {
      this.setAttribute("src", v);
      // (In the page, `announceLoads` has said so already; this is for `new Image()` preloading.)
      if (!connected(this) && !this._announced) { this._announced = true; setTimeout(() => this.dispatchEvent(new Event("load")), 0); }
    },
  });
  // The Web Audio API, silent: graphs can be built, sources start and end on time, nothing sounds.
  class AudioParam {
    constructor(value) { this.value = value; this.defaultValue = value; this.minValue = -3.4028234663852886e38; this.maxValue = 3.4028234663852886e38; this.automationRate = "a-rate"; }
    setValueAtTime(v) { this.value = v; return this; }
    linearRampToValueAtTime(v) { this.value = v; return this; }
    exponentialRampToValueAtTime(v) { this.value = v; return this; }
    setTargetAtTime(v) { this.value = v; return this; }
    setValueCurveAtTime(values) { if (values && values.length) this.value = values[values.length - 1]; return this; }
    cancelScheduledValues() { return this; }
    cancelAndHoldAtTime() { return this; }
  }
  class AudioNode extends EventTarget {
    constructor(context, params) {
      super();
      this.context = context; this.numberOfInputs = 1; this.numberOfOutputs = 1;
      this.channelCount = 2; this.channelCountMode = "max"; this.channelInterpretation = "speakers";
      for (const [name, value] of Object.entries(params || {})) this[name] = new AudioParam(value);
    }
    connect(destination) { return destination; }
    disconnect() {}
  }
  class AudioBuffer {
    constructor(options) {
      this.sampleRate = options.sampleRate; this.length = options.length; this.numberOfChannels = options.numberOfChannels || 1;
      this.duration = this.length / this.sampleRate;
      this._channels = Array.from({ length: this.numberOfChannels }, () => new Float32Array(this.length));
    }
    getChannelData(i) { return this._channels[i]; }
    copyFromChannel(dest, i, offset) { dest.set(this._channels[i].subarray(offset || 0, (offset || 0) + dest.length)); }
    copyToChannel(source, i, offset) { this._channels[i].set(source, offset || 0); }
  }
  class AudioScheduledSourceNode extends AudioNode {
    constructor(context, params) { super(context, params); this.onended = null; this.numberOfInputs = 0; }
    start(when) {
      const ms = Math.max(0, ((when || 0) - this.context.currentTime) * 1000) + (this.buffer && !this.loop ? this.buffer.duration * 1000 : 0);
      if (this.loop) return;
      this._timer = setTimeout(() => { const e = new Event("ended"); if (typeof this.onended === "function") guarded(this.onended, this, [e]); this.dispatchEvent(e); }, ms);
    }
    stop() { if (this._timer) { clearTimeout(this._timer); this._timer = 0; const e = new Event("ended"); setTimeout(() => { if (typeof this.onended === "function") guarded(this.onended, this, [e]); this.dispatchEvent(e); }, 0); } }
  }
  class BaseAudioContext extends EventTarget {
    constructor(options) {
      super();
      this.sampleRate = (options && options.sampleRate) || 48000; this.state = "running"; this.onstatechange = null;
      this.baseLatency = 0; this.outputLatency = 0; this.sinkId = ""; this._began = host(OP.NOW);
      this.destination = new AudioNode(this); this.destination.maxChannelCount = 2; this.destination.numberOfOutputs = 0;
      this.listener = new AudioNode(this, { positionX: 0, positionY: 0, positionZ: 0, forwardX: 0, forwardY: 0, forwardZ: -1, upX: 0, upY: 1, upZ: 0 });
    }
    get currentTime() { return this.state === "closed" ? this._stopped || 0 : (host(OP.NOW) - this._began) / 1000; }
    _state(state) { if (this.state === state) return Promise.resolve(); this.state = state; const e = new Event("statechange"); if (typeof this.onstatechange === "function") guarded(this.onstatechange, this, [e]); this.dispatchEvent(e); return Promise.resolve(); }
    resume() { return this.state === "closed" ? Promise.reject(new DOMException("The context is closed", "InvalidStateError")) : this._state("running"); }
    suspend() { return this._state("suspended"); }
    close() { this._stopped = this.currentTime; return this._state("closed"); }
    setSinkId(id) { this.sinkId = id; return Promise.resolve(); }
    getOutputTimestamp() { return { contextTime: this.currentTime, performanceTime: host(OP.NOW) }; }
    createBuffer(channels, length, sampleRate) { return new AudioBuffer({ numberOfChannels: channels, length, sampleRate }); }
    decodeAudioData(data, ok) {
      // Nothing can be decoded here: a short silence stands in for the sound.
      const buffer = this.createBuffer(1, Math.round(this.sampleRate / 10), this.sampleRate);
      if (typeof ok === "function") setTimeout(() => ok(buffer), 0);
      return Promise.resolve(buffer);
    }
    createGain() { return new AudioNode(this, { gain: 1 }); }
    createBufferSource() { const n = new AudioScheduledSourceNode(this, { playbackRate: 1, detune: 0 }); n.buffer = null; n.loop = false; n.loopStart = 0; n.loopEnd = 0; return n; }
    createOscillator() { const n = new AudioScheduledSourceNode(this, { frequency: 440, detune: 0 }); n.type = "sine"; n.setPeriodicWave = () => {}; return n; }
    createConstantSource() { return new AudioScheduledSourceNode(this, { offset: 1 }); }
    createBiquadFilter() { const n = new AudioNode(this, { frequency: 350, detune: 0, Q: 1, gain: 0 }); n.type = "lowpass"; n.getFrequencyResponse = () => {}; return n; }
    createDynamicsCompressor() { const n = new AudioNode(this, { threshold: -24, knee: 30, ratio: 12, attack: 0.003, release: 0.25 }); n.reduction = 0; return n; }
    createStereoPanner() { return new AudioNode(this, { pan: 0 }); }
    createPanner() { const n = new AudioNode(this, { positionX: 0, positionY: 0, positionZ: 0, orientationX: 1, orientationY: 0, orientationZ: 0 }); n.setPosition = () => {}; n.setOrientation = () => {}; return n; }
    createDelay() { return new AudioNode(this, { delayTime: 0 }); }
    createAnalyser() {
      const n = new AudioNode(this);
      Object.assign(n, { fftSize: 2048, frequencyBinCount: 1024, minDecibels: -100, maxDecibels: -30, smoothingTimeConstant: 0.8,
        getFloatFrequencyData(a) { a.fill(-Infinity); }, getByteFrequencyData(a) { a.fill(0); }, getFloatTimeDomainData(a) { a.fill(0); }, getByteTimeDomainData(a) { a.fill(128); } });
      return n;
    }
    createChannelSplitter() { return new AudioNode(this); }
    createChannelMerger() { return new AudioNode(this); }
    createConvolver() { const n = new AudioNode(this); n.buffer = null; n.normalize = true; return n; }
    createWaveShaper() { const n = new AudioNode(this); n.curve = null; n.oversample = "none"; return n; }
    createIIRFilter() { return new AudioNode(this); }
    createPeriodicWave() { return {}; }
    createMediaElementSource(element) { const n = new AudioNode(this); n.mediaElement = element; return n; }
    createMediaStreamSource(stream) { const n = new AudioNode(this); n.mediaStream = stream; return n; }
    createMediaStreamDestination() { const n = new AudioNode(this); n.stream = null; return n; }
    createScriptProcessor() { const n = new AudioNode(this); n.onaudioprocess = null; return n; }
  }
  class AudioContext extends BaseAudioContext {}
  class OfflineAudioContext extends BaseAudioContext {
    constructor(channels, length, sampleRate) {
      const o = typeof channels === "object" ? channels : { numberOfChannels: channels, length, sampleRate };
      super(o); this.length = o.length; this._channels = o.numberOfChannels || 1; this.state = "suspended";
    }
    startRendering() { return Promise.resolve(this.createBuffer(this._channels, this.length, this.sampleRate)); }
  }
  const Audio = function Audio(src) { const el = document.createElement("audio"); if (src !== undefined) el.setAttribute("src", src); return el; };
  Audio.prototype = exported.HTMLAudioElement.prototype;
  // Another document isn't available; parsing gives the parsed tree with a document's lookups.
  // A document of its own (what DOMParser and createHTMLDocument make): its node is the <html>
  // element it was parsed into, kept out of the page, so Document's own methods work on it
  // (sanitizers such as DOMPurify call them on it directly).
  const detachedDocument = (root, type) => {
    const doc = Object.create(Document.prototype);
    doc[ID] = root[ID];
    const child = (name) => Array.from(root.children).find((c) => c.localName === name) || null;
    const fixed = (value) => ({ value, configurable: true });
    Object.defineProperties(doc, {
      documentElement: { get: () => root, configurable: true },
      head: { get: () => child("head"), configurable: true },
      body: { get: () => child("body"), configurable: true },
      firstChild: { get: () => root, configurable: true }, lastChild: { get: () => root, configurable: true },
      firstElementChild: { get: () => root, configurable: true }, lastElementChild: { get: () => root, configurable: true },
      childNodes: { get: () => { const l = new NodeList(); l.push(root); return l; }, configurable: true },
      children: { get: () => { const l = new HTMLCollection(); l.push(root); return l; }, configurable: true },
      parentNode: fixed(null), parentElement: fixed(null), ownerDocument: fixed(null), defaultView: fixed(null), location: fixed(null),
      contentType: fixed(type), URL: fixed("about:blank"), documentURI: fixed("about:blank"), readyState: fixed("complete"),
      isConnected: fixed(false),
      // (The page's id table only knows its own elements.)
      getElementById: fixed((id) => root.querySelector("#" + CSS.escape(String(id)))),
    });
    return doc;
  };
  class DOMParser {
    parseFromString(text, type) {
      const root = document.createElement("html");
      root.innerHTML = String(text);
      // (A document always has a body to put things in.)
      if (!Array.from(root.children).some((c) => c.localName === "body")) root.appendChild(document.createElement("body"));
      return detachedDocument(root, String(type || "text/html"));
    }
  }
  class XMLSerializer { serializeToString(node) { return node.nodeType === 1 ? node.outerHTML : node.nodeType === 9 ? node.documentElement.outerHTML : node.textContent; } }

  // What is the same in a page and in a worker.
  const everywhere = {
    self: global, navigator, performance, isSecureContext: true, name: "",
    structuredClone: (v) => clone(v), reportError: report, btoa, atob,
    Event, CustomEvent, ErrorEvent, PromiseRejectionEvent, MessageEvent, ProgressEvent, EventTarget, AbortController, AbortSignal, DOMException,
    CryptoKey, URL, URLSearchParams, TextEncoder, TextDecoder, MessageChannel, MessagePort,
    fetch, Headers, Request, Response, XMLHttpRequest, XMLHttpRequestUpload, FormData, Blob, File, FileReader, ReadableStream,
    crypto, BroadcastChannel, WritableStream, TransformStream, CompressionStream, DecompressionStream, TextDecoderStream, TextEncoderStream,
  };
  let onerror = null;
  Object.defineProperty(global, "onerror", { configurable: true, get() { return onerror; }, set(f) { onerror = typeof f === "function" ? f : null; } });
  if (inWorker) {
    // The global object of a worker: no window and no document, and `postMessage` reaches the page.
    class WorkerGlobalScope extends EventTarget { constructor() { throw new TypeError("Illegal constructor"); } }
    class DedicatedWorkerGlobalScope extends WorkerGlobalScope {}
    handlerProps(DedicatedWorkerGlobalScope.prototype, null, ["message", "messageerror", "unhandledrejection", "rejectionhandled", "online", "offline", "languagechange"]);
    try { Object.setPrototypeOf(global, DedicatedWorkerGlobalScope.prototype); } catch (e) {
      for (const k of ["addEventListener", "removeEventListener", "dispatchEvent"]) define(global, { [k]: EventTarget.prototype[k] });
    }
    const where = {};
    ["href", ...urlParts].forEach((part, i) => Object.defineProperty(where, part, { enumerable: true, get() { return parseURL(host(OP.LOCATION))[i]; } }));
    where.toString = () => host(OP.LOCATION);
    define(global, Object.assign({
      location: where, origin: parseURL(host(OP.LOCATION))[8], WorkerGlobalScope, DedicatedWorkerGlobalScope,
      postMessage(data) { host(OP.WORKER_SEND, packed(data)); },
      close() { host(OP.WORKER_CLOSE); },
      // (Proof-of-work captchas hash in WebAssembly in a worker: Brave Search's does.)
      ...(hostBuffer ? { WebAssembly } : {}),
      importScripts(...urls) { if (urls.length) throw new DOMException("importScripts() is not available yet", "NetworkError"); },
    }, everywhere));
  } else {
    // The global object is the window.
    const windowProto = Object.create(EventTarget.prototype);
    handlerProps(windowProto, ["error"]);
    try { Object.setPrototypeOf(global, windowProto); } catch (e) {
      for (const k of ["addEventListener", "removeEventListener", "dispatchEvent"]) define(global, { [k]: EventTarget.prototype[k] });
    }
    const local = makeStorage(true), session = makeStorage(false);
    const getters = {
      innerWidth: () => viewport()[0], innerHeight: () => viewport()[1], outerWidth: () => viewport()[0], outerHeight: () => viewport()[1],
      scrollX: () => viewport()[2], scrollY: () => viewport()[3], pageXOffset: () => viewport()[2], pageYOffset: () => viewport()[3],
      screenX: () => 0, screenY: () => 0, screenLeft: () => 0, screenTop: () => 0,
    };
    for (const k of Object.keys(getters)) Object.defineProperty(global, k, { configurable: true, enumerable: true, get: getters[k] });
    Object.defineProperty(global, "location", { configurable: true, enumerable: true, get() { return location; }, set(v) { host(OP.NAVIGATE, String(v), false); } });
    define(global, Object.assign({
      window: global, top: global, parent: global, frames: global, document, navigator, history, customElements, performance, CSS,
      localStorage: local, sessionStorage: session, devicePixelRatio: 1, origin: parseURL(host(OP.LOCATION))[8], closed: false, length: 0,
      frameElement: null, opener: null,
      screen: { width: 1280, height: 720, availWidth: 1280, availHeight: 720, colorDepth: 24, pixelDepth: 24, orientation: { type: "landscape-primary", angle: 0, addEventListener() {} } },
      visualViewport: null,
      getComputedStyle: (el, pseudo) => computed(el, pseudo),
      matchMedia: mediaList,
      getSelection: () => selection,
      scrollTo(x, y) { scrollCall(null, x, y, false); }, scroll(x, y) { scrollCall(null, x, y, false); }, scrollBy(x, y) { scrollCall(null, x, y, true); },
      focus() {}, blur() {}, close() {}, stop() {}, print() {},
      alert(m) { host(OP.CONSOLE, "info", "alert: " + m); }, confirm() { return false; }, prompt() { return null; },
      open() { return null; }, postMessage(data) { setTimeout(() => global.dispatchEvent(new MessageEvent("message", { data: clone(data), origin: global.origin, source: global })), 0); },
      UIEvent, MouseEvent, PointerEvent, KeyboardEvent, InputEvent, FocusEvent, SubmitEvent, WebSocket, CloseEvent, EventSource, Selection, StaticRange, ClipboardItem,
      AudioContext, OfflineAudioContext, BaseAudioContext, AudioNode, AudioParam, AudioBuffer, webkitAudioContext: AudioContext,
      CanvasRenderingContext2D, ImageData, OffscreenCanvas,
      PopStateEvent, HashChangeEvent, TransitionEvent, AnimationEvent, Animation, KeyframeEffect, AnimationPlaybackEvent, MutationObserver, Worker,
      IntersectionObserver, ResizeObserver,
      PerformanceObserver: Object.assign(class PerformanceObserver extends Observer {}, { supportedEntryTypes: [] }),
      ...svgExports,
      Node, CharacterData, Text, Comment, Element, HTMLElement, SVGElement, HTMLUnknownElement, DocumentFragment, Document, HTMLDocument: Document,
      NodeList, HTMLCollection, DOMTokenList, Attr, TreeWalker, NodeIterator, Range, ShadowRoot,
      CSSRule, CSSGroupingRule, CSSStyleRule, CSSConditionRule, CSSMediaRule, CSSSupportsRule, CSSContainerRule, CSSLayerBlockRule, CSSLayerStatementRule,
      CSSImportRule, CSSFontFaceRule, CSSKeyframesRule, CSSKeyframeRule, CSSNamespaceRule, CSSPropertyRule, CSSScopeRule, CSSStartingStyleRule, CSSStyleSheet, Notification, Image, Audio, DOMParser, XMLSerializer,
      Window: function Window() { throw new TypeError("Illegal constructor"); },
      NodeFilter: { SHOW_ALL: 0xffffffff, SHOW_ELEMENT: 1, SHOW_TEXT: 4, SHOW_COMMENT: 128, FILTER_ACCEPT: 1, FILTER_REJECT: 2, FILTER_SKIP: 3 },
    }, everywhere, exported));
    if (hostBuffer) define(global, { WebAssembly });
    global.Window.prototype = windowProto;
  }

  // ---- what Rust calls ----------------------------------------------------------------------
  Object.defineProperty(global, "__lineal", {
    value: {
      // Runs the timers that are due; Rust then waits for the next `WAKE`.
      tick() {
        const now = host(OP.NOW);
        const due = [];
        for (const [id, t] of timers) if (t.at <= now) due.push([id, t]);
        due.sort((a, b) => a[1].at - b[1].at || a[0] - b[0]);
        for (const [id, t] of due) {
          if (!timers.has(id)) continue; // cleared by an earlier timer
          if (t.every) t.at = now + t.every; else timers.delete(id);
          guarded(t.fn, global, t.args);
        }
        wake();
      },
      // `document.currentScript` while a script runs.
      script(id) { internal.currentScript = id === null ? null : wrap(id); },
      // A fetch() got its answer.
      fetched(id) { fetched(id); wake(); },
      // More of a streaming answer, or its end.
      fetchChunk(id, data) { fetchChunk(id, data); wake(); },
      fetchEnd(id, error) { fetchEnd(id, error); wake(); },
      // Back or forward through history, if that stays within this page.
      traverse(delta) { host(OP.EVENT_RESULT, traverse(delta)); wake(); },
      // Something happened to a WebSocket.
      socket(id, kind, a, b, c) { socketEvent(id, kind, a, b, c); wake(); },
      // In a worker: the page sent a message.
      message(data) { global.dispatchEvent(new MessageEvent("message", { data: unpacked(data) })); wake(); },
      // In a page: one of its workers sent a message, or failed.
      workerEvent(id, kind, data) { workerEvent(id, kind, data); wake(); },
      // An external script finished (or could not be loaded): tell whoever is listening on it.
      scriptDone(id, ok) {
        const el = wrap(id);
        if (!el) return;
        const event = new Event(ok ? "load" : "error");
        el.dispatchEvent(event);
        wake();
      },
      // The page has been parsed and its scripts have run.
      loaded() {
        internal.readyState = "interactive";
        document.dispatchEvent(new Event("readystatechange"));
        document.dispatchEvent(new Event("DOMContentLoaded", { bubbles: true }));
        internal.readyState = "complete";
        document.dispatchEvent(new Event("readystatechange"));
        global.dispatchEvent(new Event("load"));
        global.dispatchEvent(new Event("pageshow"));
        wake();
      },
      // A user event on a node (null: the window). Tells Rust whether what the event normally
      // does may still happen.
      dispatch(id, type, init) {
        // Nobody ever asked to hear about pointer movement: don't spend time on it.
        if (/^(mouse(move|over|out|enter|leave)|pointer(move|over|out|enter|leave))$/.test(type) && !heard.has(type)) return;
        const target = id === null ? global : wrap(id);
        if (!target) return;
        let go = true;
        if (type === "focus") moveFocus(target, false);
        else if (type === "blur") { if (internal.active === target) moveFocus(null, false); }
        else if (type !== "focusin" && type !== "focusout") go = userEvent(target, type, init || {});
        host(OP.EVENT_RESULT, go);
        wake();
      },
      // The default action of the last user event has run.
      afterDefault() {
        const list = toggled;
        toggled = [];
        for (const [el, before] of list) {
          const now = el._name === "select" ? el.value : el.checked;
          if (now === before) continue;
          el.dispatchEvent(new Event("input", { bubbles: true }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        }
        if (list.length) wake();
      },
      // For `--js`: what the page is still waiting on.
      stats() { return { timers: timers.size, nextTimerIn: Math.min(...Array.from(timers.values(), (t) => t.at - host(OP.NOW))), fetches: fetching.size, observers: observers.size, nodes: nodes.size, customElements: registry.size }; },
      report,
    },
  });
  // What idb.js (IndexedDB, evaluated next) builds on.
  global.__idbLib = inWorker ? { clone, define, handlerProps } : {
    clone, define, handlerProps,
    // Databases kept by Rust per site and container, as text.
    save(name, plain) { host(OP.IDB_SAVE, name, plain === null ? null : packed(plain)); },
    load(name) { const text = host(OP.IDB_LOAD, name); return text === null ? null : unpacked(text); },
    names() { return JSON.parse(host(OP.IDB_NAMES)); },
  };
})(globalThis);
