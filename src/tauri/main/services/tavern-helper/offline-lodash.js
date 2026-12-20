// @ts-check

export const OFFLINE_LODASH_BODY = `
  // ---------------- Path & Deep Helpers ----------------
  function parsePath(path) {
    if (Array.isArray(path)) return path.map(String);
    if (typeof path === 'number') return [String(path)];
    if (typeof path !== 'string' || !path) return [];
    const out = [];
    let cur = '';
    for (let i = 0; i < path.length; i += 1) {
      const ch = path[i];
      if (ch === '.') {
        if (cur) { out.push(cur); cur = ''; }
      } else if (ch === '[') {
        if (cur) { out.push(cur); cur = ''; }
        let seg = '';
        const q = path[i + 1];
        if (q === "'" || q === '"') {
          i += 2;
          while (i < path.length) {
            if (path[i] === '\\\\' && i + 1 < path.length) { seg += path[i + 1]; i += 2; continue; }
            if (path[i] === q) { break; }
            seg += path[i]; i += 1;
          }
          while (i < path.length && path[i] !== ']') i += 1;
        } else {
          i += 1;
          while (i < path.length && path[i] !== ']') { seg += path[i]; i += 1; }
          seg = seg.trim();
        }
        if (seg) out.push(seg);
      } else {
        cur += ch;
      }
    }
    if (cur) out.push(cur);
    return out;
  }

  const isPlainObject = (v) => {
    if (v === null || typeof v !== 'object') return false;
    const proto = Object.getPrototypeOf(v);
    return proto === Object.prototype || proto === null;
  };

  function cloneDeep(value, seen) {
    if (value === null || typeof value !== 'object') return value;
    if (value instanceof Date) return new Date(value.getTime());
    if (value instanceof RegExp) return new RegExp(value.source, value.flags);
    const map = seen || new WeakMap();
    if (map.has(value)) return map.get(value);
    if (Array.isArray(value)) {
      const copy = [];
      map.set(value, copy);
      for (let i = 0; i < value.length; i += 1) copy[i] = cloneDeep(value[i], map);
      return copy;
    }
    if (value instanceof Map) {
      const copy = new Map();
      map.set(value, copy);
      value.forEach((v, k) => copy.set(cloneDeep(k, map), cloneDeep(v, map)));
      return copy;
    }
    if (value instanceof Set) {
      const copy = new Set();
      map.set(value, copy);
      value.forEach((v) => copy.add(cloneDeep(v, map)));
      return copy;
    }
    const copy = {};
    map.set(value, copy);
    for (const k of Object.keys(value)) copy[k] = cloneDeep(value[k], map);
    return copy;
  }

  function isEqual(a, b, seen) {
    if (Object.is(a, b)) return true;
    if (a === null || b === null || typeof a !== 'object' || typeof b !== 'object') return false;
    if (a instanceof Date && b instanceof Date) return a.getTime() === b.getTime();
    if (a instanceof RegExp && b instanceof RegExp) return a.source === b.source && a.flags === b.flags;
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    const visited = seen || new WeakMap();
    if (visited.get(a) === b) return true;
    visited.set(a, b);
    if (Array.isArray(a)) {
      if (a.length !== b.length) return false;
      for (let i = 0; i < a.length; i += 1) if (!isEqual(a[i], b[i], visited)) return false;
      return true;
    }
    const ka = Object.keys(a);
    const kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    for (const k of ka) {
      if (!Object.prototype.hasOwnProperty.call(b, k) || !isEqual(a[k], b[k], visited)) return false;
    }
    return true;
  }

  function get(obj, path, defaultValue) {
    if (obj === null || obj === undefined) return defaultValue;
    if (typeof path === 'string' && Object.prototype.hasOwnProperty.call(obj, path)) {
      const direct = obj[path];
      return direct === undefined ? defaultValue : direct;
    }
    const parts = parsePath(path);
    if (parts.length === 0) return defaultValue;
    let cur = obj;
    for (const seg of parts) {
      if (cur === null || cur === undefined || typeof cur !== 'object') return defaultValue;
      cur = cur[seg];
    }
    return cur === undefined ? defaultValue : cur;
  }

  function has(obj, path) {
    if (obj === null || obj === undefined || typeof obj !== 'object') return false;
    if (typeof path === 'string' && Object.prototype.hasOwnProperty.call(obj, path)) return true;
    const parts = parsePath(path);
    if (parts.length === 0) return false;
    let cur = obj;
    for (const seg of parts) {
      if (cur === null || cur === undefined || typeof cur !== 'object' || !(seg in cur)) return false;
      cur = cur[seg];
    }
    return true;
  }

  function set(obj, path, value) {
    if (obj === null || typeof obj !== 'object') return obj;
    const parts = parsePath(path);
    if (parts.length === 0) return obj;
    let cur = obj;
    for (let i = 0; i < parts.length - 1; i += 1) {
      const seg = parts[i];
      if (seg === '__proto__' || seg === 'constructor' || seg === 'prototype') return obj;
      const next = parts[i + 1];
      const wantsArray = /^(?:0|[1-9]\\d*)$/.test(next);
      if (cur[seg] === null || typeof cur[seg] !== 'object') {
        cur[seg] = wantsArray ? [] : {};
      }
      cur = cur[seg];
    }
    const last = parts[parts.length - 1];
    if (last === '__proto__' || last === 'constructor' || last === 'prototype') return obj;
    cur[last] = value;
    return obj;
  }

  function unset(obj, path) {
    if (obj === null || typeof obj !== 'object') return false;
    if (typeof path === 'string' && Object.prototype.hasOwnProperty.call(obj, path)) {
      return delete obj[path];
    }
    const parts = parsePath(path);
    if (parts.length === 0) return false;
    let cur = obj;
    for (let i = 0; i < parts.length - 1; i += 1) {
      if (cur === null || typeof cur !== 'object' || !(parts[i] in cur)) return false;
      cur = cur[parts[i]];
    }
    const last = parts[parts.length - 1];
    if (cur === null || typeof cur !== 'object' || !Object.prototype.hasOwnProperty.call(cur, last)) return false;
    if (Array.isArray(cur) && /^(?:0|[1-9]\\d*)$/.test(last)) {
      const idx = Number(last);
      if (idx < cur.length) { cur.splice(idx, 1); return true; }
      return false;
    }
    return delete cur[last];
  }

  function mergeWith(target, ...rest) {
    const customizer = typeof rest[rest.length - 1] === 'function' ? rest.pop() : null;
    if (!target || typeof target !== 'object') return target;
    for (const src of rest) {
      if (!src || typeof src !== 'object') continue;
      for (const k of Object.keys(src)) {
        if (k === '__proto__' || k === 'constructor' || k === 'prototype') continue;
        const sv = src[k];
        const tv = target[k];
        if (customizer) {
          const custom = customizer(tv, sv, k, target, src);
          if (custom !== undefined) { target[k] = custom; continue; }
        }
        if (isPlainObject(tv) && isPlainObject(sv)) {
          mergeWith(tv, sv, ...(customizer ? [customizer] : []));
        } else if (sv !== undefined) {
          target[k] = cloneDeep(sv);
        }
      }
    }
    return target;
  }

  function defaultsDeep(target, ...sources) {
    if (!target || typeof target !== 'object') return target;
    for (const src of sources) {
      if (!src || typeof src !== 'object') continue;
      for (const k of Object.keys(src)) {
        if (k === '__proto__' || k === 'constructor' || k === 'prototype') continue;
        if (target[k] === undefined) {
          target[k] = cloneDeep(src[k]);
        } else if (isPlainObject(target[k]) && isPlainObject(src[k])) {
          defaultsDeep(target[k], src[k]);
        }
      }
    }
    return target;
  }

  function toIteratee(iter) {
    if (typeof iter === 'function') return iter;
    if (typeof iter === 'string') return (item) => get(item, iter);
    if (Array.isArray(iter)) return (item) => isEqual(get(item, iter[0]), iter[1]);
    if (iter && typeof iter === 'object') {
      return (item) => Object.keys(iter).every((k) => isEqual(item && item[k], iter[k]));
    }
    return (x) => x;
  }

  const lodash = {
    get,
    set,
    unset,
    has,
    update: (obj, path, updater) => set(obj, path, updater(get(obj, path))),
    merge: (target, ...sources) => mergeWith(target, ...sources),
    mergeWith,
    defaults: (target, ...sources) => {
      if (!target || typeof target !== 'object') return target;
      for (const src of sources) {
        if (!src || typeof src !== 'object') continue;
        for (const k of Object.keys(src)) if (target[k] === undefined) target[k] = src[k];
      }
      return target;
    },
    defaultsDeep,
    assign: Object.assign,
    clone: (v) => (Array.isArray(v) ? v.slice() : (isPlainObject(v) ? Object.assign({}, v) : v)),
    cloneDeep,
    isEqual,
    isEmpty: (v) => {
      if (v == null) return true;
      if (Array.isArray(v) || typeof v === 'string') return v.length === 0;
      if (v instanceof Map || v instanceof Set) return v.size === 0;
      if (typeof v === 'object') return Object.keys(v).length === 0;
      return true;
    },
    isPlainObject,
    isObject: (v) => v !== null && (typeof v === 'object' || typeof v === 'function'),
    isNil: (v) => v === null || v === undefined,
    isNull: (v) => v === null,
    isUndefined: (v) => v === undefined,
    isString: (v) => typeof v === 'string',
    isNumber: (v) => typeof v === 'number',
    isBoolean: (v) => typeof v === 'boolean',
    isArray: Array.isArray,
    isFunction: (v) => typeof v === 'function',
    uniq: (arr) => (Array.isArray(arr) ? Array.from(new Set(arr)) : []),
    uniqBy: (arr, iter) => {
      if (!Array.isArray(arr)) return [];
      const fn = toIteratee(iter);
      const seen = new Set();
      return arr.filter((x) => { const k = fn(x); if (seen.has(k)) return false; seen.add(k); return true; });
    },
    compact: (arr) => (Array.isArray(arr) ? arr.filter(Boolean) : []),
    flatten: (arr) => (Array.isArray(arr) ? arr.flat(1) : []),
    flattenDeep: (arr) => (Array.isArray(arr) ? arr.flat(Infinity) : []),
    chunk: (arr, size = 1) => {
      if (!Array.isArray(arr) || size <= 0) return [];
      const out = [];
      for (let i = 0; i < arr.length; i += size) out.push(arr.slice(i, i + size));
      return out;
    },
    first: (arr) => (Array.isArray(arr) ? arr[0] : undefined),
    head: (arr) => (Array.isArray(arr) ? arr[0] : undefined),
    last: (arr) => (Array.isArray(arr) && arr.length ? arr[arr.length - 1] : undefined),
    tail: (arr) => (Array.isArray(arr) ? arr.slice(1) : []),
    take: (arr, n = 1) => (Array.isArray(arr) ? arr.slice(0, Math.max(0, n)) : []),
    drop: (arr, n = 1) => (Array.isArray(arr) ? arr.slice(Math.max(0, n)) : []),
    range: (start, end, step) => {
      let s = start, e = end, st = step;
      if (e === undefined) { e = s; s = 0; }
      if (st === undefined) st = s < e ? 1 : -1;
      const out = [];
      if (st === 0) return out;
      for (let v = s; st > 0 ? v < e : v > e; v += st) out.push(v);
      return out;
    },
    zip: (...arrs) => {
      const len = Math.max(0, ...arrs.map((a) => (Array.isArray(a) ? a.length : 0)));
      return Array.from({ length: len }, (_, i) => arrs.map((a) => (Array.isArray(a) ? a[i] : undefined)));
    },
    fromPairs: (pairs) => Object.fromEntries(Array.isArray(pairs) ? pairs : []),
    toPairs: (obj) => (obj && typeof obj === 'object' ? Object.entries(obj) : []),
    sum: (arr) => (Array.isArray(arr) ? arr.reduce((a, b) => a + Number(b || 0), 0) : 0),
    sumBy: (arr, iter) => {
      const fn = toIteratee(iter);
      return Array.isArray(arr) ? arr.reduce((a, b) => a + Number(fn(b) || 0), 0) : 0;
    },
    clamp: (n, lo, hi) => (hi === undefined ? Math.min(n, lo) : Math.min(Math.max(n, lo), hi)),
    pick: (obj, keys) => {
      const out = {};
      if (!obj || typeof obj !== 'object') return out;
      for (const k of Array.isArray(keys) ? keys : [keys]) {
        if (Object.prototype.hasOwnProperty.call(obj, k)) out[k] = obj[k];
      }
      return out;
    },
    omit: (obj, keys) => {
      const out = {};
      if (!obj || typeof obj !== 'object') return out;
      const skip = new Set(Array.isArray(keys) ? keys : [keys]);
      for (const k of Object.keys(obj)) if (!skip.has(k)) out[k] = obj[k];
      return out;
    },
    pickBy: (obj, pred = Boolean) => {
      const out = {};
      if (!obj || typeof obj !== 'object') return out;
      for (const [k, v] of Object.entries(obj)) if (pred(v, k)) out[k] = v;
      return out;
    },
    omitBy: (obj, pred = Boolean) => {
      const out = {};
      if (!obj || typeof obj !== 'object') return out;
      for (const [k, v] of Object.entries(obj)) if (!pred(v, k)) out[k] = v;
      return out;
    },
    keys: (o) => (o && typeof o === 'object' ? Object.keys(o) : []),
    values: (o) => (o && typeof o === 'object' ? Object.values(o) : []),
    entries: (o) => (o && typeof o === 'object' ? Object.entries(o) : []),
    mapValues: (o, iter) => {
      const out = {};
      if (!o || typeof o !== 'object') return out;
      const fn = toIteratee(iter);
      for (const [k, v] of Object.entries(o)) out[k] = fn(v, k, o);
      return out;
    },
    mapKeys: (o, iter) => {
      const out = {};
      if (!o || typeof o !== 'object') return out;
      const fn = toIteratee(iter);
      for (const [k, v] of Object.entries(o)) out[fn(v, k, o)] = v;
      return out;
    },
    groupBy: (col, iter) => {
      const out = {};
      const fn = toIteratee(iter);
      for (const item of Array.isArray(col) ? col : Object.values(col || {})) {
        const k = String(fn(item));
        (out[k] || (out[k] = [])).push(item);
      }
      return out;
    },
    keyBy: (col, iter) => {
      const out = {};
      const fn = toIteratee(iter);
      for (const item of Array.isArray(col) ? col : Object.values(col || {})) out[String(fn(item))] = item;
      return out;
    },
    sortBy: (col, iter) => {
      const arr = Array.isArray(col) ? col.slice() : Object.values(col || {});
      const fns = (Array.isArray(iter) ? iter : [iter]).map(toIteratee);
      return arr.sort((a, b) => {
        for (const fn of fns) {
          const av = fn(a), bv = fn(b);
          if (av < bv) return -1;
          if (av > bv) return 1;
        }
        return 0;
      });
    },
    orderBy: (col, iters, orders) => {
      const arr = Array.isArray(col) ? col.slice() : Object.values(col || {});
      const fns = (Array.isArray(iters) ? iters : [iters]).map(toIteratee);
      const dirs = Array.isArray(orders) ? orders : [orders || 'asc'];
      return arr.sort((a, b) => {
        for (let i = 0; i < fns.length; i += 1) {
          const av = fns[i](a), bv = fns[i](b);
          const mult = dirs[i] === 'desc' ? -1 : 1;
          if (av < bv) return -1 * mult;
          if (av > bv) return 1 * mult;
        }
        return 0;
      });
    },
    find: (col, pred) => (Array.isArray(col) ? col : Object.values(col || {})).find(toIteratee(pred)),
    filter: (col, pred) => (Array.isArray(col) ? col : Object.values(col || {})).filter(toIteratee(pred)),
    map: (col, iter) => {
      const fn = toIteratee(iter);
      return Array.isArray(col) ? col.map(fn) : Object.entries(col || {}).map(([k, v]) => fn(v, k, col));
    },
    forEach: (col, fn) => {
      if (Array.isArray(col)) col.forEach(fn);
      else if (col && typeof col === 'object') Object.entries(col).forEach(([k, v]) => fn(v, k, col));
      return col;
    },
    reduce: (col, fn, acc) => {
      const items = Array.isArray(col) ? col : Object.values(col || {});
      return acc === undefined ? items.reduce(fn) : items.reduce(fn, acc);
    },
    some: (col, pred) => (Array.isArray(col) ? col : Object.values(col || {})).some(toIteratee(pred)),
    every: (col, pred) => (Array.isArray(col) ? col : Object.values(col || {})).every(toIteratee(pred)),
    includes: (col, val) => (typeof col === 'string' ? col.includes(val) : (Array.isArray(col) ? col.includes(val) : Object.values(col || {}).includes(val))),
    debounce: (fn, wait = 0) => {
      let timer = null;
      const wrapped = function (...args) {
        if (timer) clearTimeout(timer);
        timer = setTimeout(() => { timer = null; fn.apply(this, args); }, wait);
      };
      wrapped.cancel = () => { if (timer) { clearTimeout(timer); timer = null; } };
      return wrapped;
    },
    throttle: (fn, wait = 0) => {
      let last = 0;
      return function (...args) {
        const now = Date.now();
        if (now - last >= wait) { last = now; return fn.apply(this, args); }
      };
    },
    noop: () => {},
    identity: (x) => x,
    escape: (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    unescape: (s) => String(s ?? '').replace(/&(amp|lt|gt|quot|#39);/g, (m) => ({ '&amp;': '&', '&lt;': '<', '&gt;': '>', '&quot;': '"', '&#39;': "'" }[m])),
    kebabCase: (s) => String(s ?? '').replace(/([a-z])([A-Z])/g, '$1-$2').replace(/[^a-zA-Z0-9]+/g, '-').replace(/^-|-$/g, '').toLowerCase(),
    camelCase: (s) => String(s ?? '').replace(/[^a-zA-Z0-9]+(.)/g, (_, c) => c.toUpperCase()).replace(/^./, (c) => c.toLowerCase()),
    snakeCase: (s) => String(s ?? '').replace(/([a-z])([A-Z])/g, '$1_$2').replace(/[^a-zA-Z0-9]+/g, '_').replace(/^_|_$/g, '').toLowerCase(),
    startCase: (s) => String(s ?? '').replace(/([a-z])([A-Z])/g, '$1 $2').replace(/[_-]+/g, ' ').replace(/\\b\\w/g, (c) => c.toUpperCase()).trim(),
    truncate: (s, opts = {}) => {
      const str = String(s ?? '');
      const len = typeof opts.length === 'number' ? opts.length : 30;
      const om = opts.omission === undefined ? '...' : String(opts.omission);
      return str.length <= len ? str : str.slice(0, Math.max(0, len - om.length)) + om;
    },
    sample: (arr) => (Array.isArray(arr) && arr.length ? arr[Math.floor(Math.random() * arr.length)] : undefined),
    shuffle: (arr) => {
      const a = Array.isArray(arr) ? arr.slice() : [];
      for (let i = a.length - 1; i > 0; i -= 1) { const j = Math.floor(Math.random() * (i + 1)); [a[i], a[j]] = [a[j], a[i]]; }
      return a;
    },
    random: (lo = 0, hi = 1, floating = false) => {
      if (floating || !Number.isInteger(lo) || !Number.isInteger(hi)) return lo + Math.random() * (hi - lo);
      return Math.floor(Math.random() * (hi - lo + 1)) + lo;
    },
    times: (n, iter = (i) => i) => Array.from({ length: Math.max(0, n) }, (_, i) => iter(i)),
  };

`;
