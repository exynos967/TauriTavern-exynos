// @ts-check

export const OFFLINE_ZOD_BODY = `
  // ---------------- Offline Zod Core (MVU Compatible) ----------------
  class ZodError extends Error {
    constructor(issues) {
      super(JSON.stringify(issues));
      this.name = 'ZodError';
      this.issues = issues;
      this.errors = issues;
    }
  }
  function makeSchema(validateFn, extra) {
    const schema = Object.assign({
      _validate: validateFn,
      safeParse(input, path) {
        const res = validateFn(input, path || []);
        return res.ok ? { success: true, data: res.data } : { success: false, error: new ZodError(res.issues) };
      },
      parse(input) {
        const res = this.safeParse(input, []);
        if (!res.success) throw res.error;
        return res.data;
      },
      optional() {
        return makeSchema((v, p) => (v === undefined ? { ok: true, data: undefined } : validateFn(v, p)), { _inner: schema });
      },
      nullable() {
        return makeSchema((v, p) => (v === null ? { ok: true, data: null } : validateFn(v, p)), { _inner: schema });
      },
      nullish() { return this.optional().nullable(); },
      default(defVal) {
        return makeSchema((v, p) => {
          const val = v === undefined ? (typeof defVal === 'function' ? defVal() : cloneDeep(defVal)) : v;
          return validateFn(val, p);
        });
      },
      catch(fallback) {
        return makeSchema((v, p) => {
          const res = validateFn(v, p);
          if (res.ok) return res;
          return { ok: true, data: typeof fallback === 'function' ? fallback({ input: v, error: new ZodError(res.issues) }) : cloneDeep(fallback) };
        });
      },
      refine(check, msg) {
        return makeSchema((v, p) => {
          const res = validateFn(v, p);
          if (!res.ok) return res;
          if (!check(res.data)) {
            const message = typeof msg === 'string' ? msg : (msg && msg.message) || 'Invalid input';
            return { ok: false, issues: [{ code: 'custom', path: p, message }] };
          }
          return res;
        });
      },
      transform(fn) {
        return makeSchema((v, p) => {
          const res = validateFn(v, p);
          if (!res.ok) return res;
          try { return { ok: true, data: fn(res.data) }; }
          catch (err) { return { ok: false, issues: [{ code: 'custom', path: p, message: String(err && err.message || err) }] }; }
        });
      },
      pipe(next) {
        return makeSchema((v, p) => {
          const res = validateFn(v, p);
          return res.ok ? next._validate(res.data, p) : res;
        });
      },
      or(other) { return z.union([schema, other]); },
      describe(desc) { return makeSchema(validateFn, Object.assign({}, extra, { description: desc })); },
      readonly() { return schema; },
      brand() { return schema; },
    }, extra || {});
    return schema;
  }
  function makeStringSchema(checks, coerce) {
    const fn = (v, p) => {
      const val = coerce ? String(v) : v;
      if (typeof val !== 'string') return { ok: false, issues: [{ code: 'invalid_type', expected: 'string', received: typeof val, path: p, message: 'Expected string' }] };
      let cur = val;
      for (const c of checks) {
        const r = c(cur, p);
        if (!r.ok) return r;
        if (r.value !== undefined) cur = r.value;
      }
      return { ok: true, data: cur };
    };
    const add = (c) => makeStringSchema(checks.concat([c]), coerce);
    return makeSchema(fn, {
      min: (n, m) => add((s, p) => (s.length >= n ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'String too short' }] })),
      max: (n, m) => add((s, p) => (s.length <= n ? { ok: true } : { ok: false, issues: [{ code: 'too_big', path: p, message: m || 'String too long' }] })),
      length: (n, m) => add((s, p) => (s.length === n ? { ok: true } : { ok: false, issues: [{ code: 'custom', path: p, message: m || 'Invalid length' }] })),
      nonempty: (m) => add((s, p) => (s.length > 0 ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'String must not be empty' }] })),
      regex: (re, m) => add((s, p) => (re.test(s) ? { ok: true } : { ok: false, issues: [{ code: 'invalid_string', path: p, message: m || 'Invalid pattern' }] })),
      startsWith: (pre, m) => add((s, p) => (s.startsWith(pre) ? { ok: true } : { ok: false, issues: [{ code: 'invalid_string', path: p, message: m || 'Invalid prefix' }] })),
      endsWith: (suf, m) => add((s, p) => (s.endsWith(suf) ? { ok: true } : { ok: false, issues: [{ code: 'invalid_string', path: p, message: m || 'Invalid suffix' }] })),
      trim: () => add((s) => ({ ok: true, value: s.trim() })),
      toLowerCase: () => add((s) => ({ ok: true, value: s.toLowerCase() })),
      toUpperCase: () => add((s) => ({ ok: true, value: s.toUpperCase() })),
    });
  }
  function makeNumberSchema(checks, coerce) {
    const fn = (v, p) => {
      const val = coerce ? Number(v) : v;
      if (typeof val !== 'number' || Number.isNaN(val)) return { ok: false, issues: [{ code: 'invalid_type', expected: 'number', received: typeof val, path: p, message: 'Expected number' }] };
      for (const c of checks) {
        const r = c(val, p);
        if (!r.ok) return r;
      }
      return { ok: true, data: val };
    };
    const add = (c) => makeNumberSchema(checks.concat([c]), coerce);
    return makeSchema(fn, {
      min: (n, m) => add((x, p) => (x >= n ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'Number too small' }] })),
      gte: (n, m) => add((x, p) => (x >= n ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'Number too small' }] })),
      gt: (n, m) => add((x, p) => (x > n ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'Number too small' }] })),
      max: (n, m) => add((x, p) => (x <= n ? { ok: true } : { ok: false, issues: [{ code: 'too_big', path: p, message: m || 'Number too large' }] })),
      lte: (n, m) => add((x, p) => (x <= n ? { ok: true } : { ok: false, issues: [{ code: 'too_big', path: p, message: m || 'Number too large' }] })),
      lt: (n, m) => add((x, p) => (x < n ? { ok: true } : { ok: false, issues: [{ code: 'too_big', path: p, message: m || 'Number too large' }] })),
      int: (m) => add((x, p) => (Number.isInteger(x) ? { ok: true } : { ok: false, issues: [{ code: 'invalid_type', path: p, message: m || 'Expected integer' }] })),
      positive: (m) => add((x, p) => (x > 0 ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'Expected positive number' }] })),
      nonnegative: (m) => add((x, p) => (x >= 0 ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'Expected non-negative number' }] })),
      negative: (m) => add((x, p) => (x < 0 ? { ok: true } : { ok: false, issues: [{ code: 'too_big', path: p, message: m || 'Expected negative number' }] })),
      nonpositive: (m) => add((x, p) => (x <= 0 ? { ok: true } : { ok: false, issues: [{ code: 'too_big', path: p, message: m || 'Expected non-positive number' }] })),
      finite: (m) => add((x, p) => (Number.isFinite(x) ? { ok: true } : { ok: false, issues: [{ code: 'custom', path: p, message: m || 'Expected finite number' }] })),
    });
  }
  function makeObjectSchema(shape, unknownMode, catchallSchema) {
    const mode = unknownMode || 'strip';
    const fn = (v, p) => {
      if (v === null || typeof v !== 'object' || Array.isArray(v)) {
        return { ok: false, issues: [{ code: 'invalid_type', expected: 'object', received: typeof v, path: p, message: 'Expected object' }] };
      }
      const out = {};
      const issues = [];
      for (const k of Object.keys(shape)) {
        const res = shape[k]._validate(v[k], p.concat([k]));
        if (res.ok) { if (res.data !== undefined) out[k] = res.data; }
        else issues.push(...res.issues);
      }
      for (const k of Object.keys(v)) {
        if (Object.prototype.hasOwnProperty.call(shape, k)) continue;
        if (catchallSchema) {
          const res = catchallSchema._validate(v[k], p.concat([k]));
          if (res.ok) out[k] = res.data;
          else issues.push(...res.issues);
        } else if (mode === 'passthrough') {
          out[k] = v[k];
        } else if (mode === 'strict') {
          issues.push({ code: 'unrecognized_keys', path: p.concat([k]), message: 'Unrecognized key: ' + k });
        }
      }
      return issues.length ? { ok: false, issues } : { ok: true, data: out };
    };
    return makeSchema(fn, {
      shape,
      passthrough: () => makeObjectSchema(shape, 'passthrough', catchallSchema),
      strict: () => makeObjectSchema(shape, 'strict', catchallSchema),
      strip: () => makeObjectSchema(shape, 'strip', catchallSchema),
      catchall: (s) => makeObjectSchema(shape, mode, s),
      partial: () => {
        const next = {};
        for (const k of Object.keys(shape)) next[k] = shape[k].optional();
        return makeObjectSchema(next, mode, catchallSchema);
      },
      pick: (mask) => {
        const next = {};
        for (const k of Object.keys(mask || {})) if (mask[k] && shape[k]) next[k] = shape[k];
        return makeObjectSchema(next, mode, catchallSchema);
      },
      omit: (mask) => {
        const next = {};
        for (const k of Object.keys(shape)) if (!mask || !mask[k]) next[k] = shape[k];
        return makeObjectSchema(next, mode, catchallSchema);
      },
      extend: (extraShape) => makeObjectSchema(Object.assign({}, shape, extraShape), mode, catchallSchema),
      merge: (other) => makeObjectSchema(Object.assign({}, shape, other && other.shape || {}), mode, catchallSchema),
      keyof: () => z.enum(Object.keys(shape)),
    });
  }
  const z = {
    ZodError,
    string: () => makeStringSchema([], false),
    number: () => makeNumberSchema([], false),
    boolean: () => makeSchema((v, p) => (typeof v === 'boolean' ? { ok: true, data: v } : { ok: false, issues: [{ code: 'invalid_type', expected: 'boolean', path: p, message: 'Expected boolean' }] })),
    null: () => makeSchema((v, p) => (v === null ? { ok: true, data: null } : { ok: false, issues: [{ code: 'invalid_type', expected: 'null', path: p, message: 'Expected null' }] })),
    undefined: () => makeSchema((v, p) => (v === undefined ? { ok: true, data: undefined } : { ok: false, issues: [{ code: 'invalid_type', expected: 'undefined', path: p, message: 'Expected undefined' }] })),
    any: () => makeSchema((v) => ({ ok: true, data: v })),
    unknown: () => makeSchema((v) => ({ ok: true, data: v })),
    void: () => makeSchema((v, p) => (v === undefined ? { ok: true, data: undefined } : { ok: false, issues: [{ code: 'invalid_type', path: p, message: 'Expected void' }] })),
    never: () => makeSchema((_v, p) => ({ ok: false, issues: [{ code: 'invalid_type', path: p, message: 'Expected never' }] })),
    literal: (lit) => makeSchema((v, p) => (Object.is(v, lit) ? { ok: true, data: v } : { ok: false, issues: [{ code: 'invalid_literal', path: p, message: 'Expected literal ' + JSON.stringify(lit) }] }), { value: lit }),
    enum: (vals) => makeSchema((v, p) => (vals.includes(v) ? { ok: true, data: v } : { ok: false, issues: [{ code: 'invalid_enum_value', path: p, message: 'Expected one of ' + vals.join(', ') }] }), { options: vals }),
    nativeEnum: (obj) => {
      const vals = Object.values(obj || {});
      return z.enum(vals);
    },
    array: (itemSchema) => {
      const makeArr = (checks) => {
        const fn = (v, p) => {
          if (!Array.isArray(v)) return { ok: false, issues: [{ code: 'invalid_type', expected: 'array', path: p, message: 'Expected array' }] };
          const out = [];
          const issues = [];
          for (let i = 0; i < v.length; i += 1) {
            const res = itemSchema._validate(v[i], p.concat([i]));
            if (res.ok) out.push(res.data);
            else issues.push(...res.issues);
          }
          for (const c of checks) { const r = c(out, p); if (!r.ok) issues.push(...r.issues); }
          return issues.length ? { ok: false, issues } : { ok: true, data: out };
        };
        return makeSchema(fn, {
          min: (n, m) => makeArr(checks.concat([(a, p) => (a.length >= n ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'Array too short' }] })])),
          max: (n, m) => makeArr(checks.concat([(a, p) => (a.length <= n ? { ok: true } : { ok: false, issues: [{ code: 'too_big', path: p, message: m || 'Array too long' }] })])),
          nonempty: (m) => makeArr(checks.concat([(a, p) => (a.length > 0 ? { ok: true } : { ok: false, issues: [{ code: 'too_small', path: p, message: m || 'Array must not be empty' }] })])),
        });
      };
      return makeArr([]);
    },
    tuple: (schemas, restSchema) => makeSchema((v, p) => {
      if (!Array.isArray(v) || v.length < schemas.length || (!restSchema && v.length > schemas.length)) {
        return { ok: false, issues: [{ code: 'invalid_type', expected: 'tuple', path: p, message: 'Expected tuple of length ' + schemas.length }] };
      }
      const out = [];
      const issues = [];
      for (let i = 0; i < v.length; i += 1) {
        const s = i < schemas.length ? schemas[i] : restSchema;
        const res = s._validate(v[i], p.concat([i]));
        if (res.ok) out.push(res.data);
        else issues.push(...res.issues);
      }
      return issues.length ? { ok: false, issues } : { ok: true, data: out };
    }, { rest: (rs) => z.tuple(schemas, rs) }),
    object: (shape) => makeObjectSchema(shape || {}, 'strip', null),
    record: (a, b) => {
      const valSchema = b || a;
      const keySchema = b ? a : null;
      return makeSchema((v, p) => {
        if (v === null || typeof v !== 'object' || Array.isArray(v)) {
          return { ok: false, issues: [{ code: 'invalid_type', expected: 'object', path: p, message: 'Expected record object' }] };
        }
        const out = {};
        const issues = [];
        for (const [k, val] of Object.entries(v)) {
          if (keySchema) {
            const kr = keySchema._validate(k, p.concat([k]));
            if (!kr.ok) issues.push(...kr.issues);
          }
          const vr = valSchema._validate(val, p.concat([k]));
          if (vr.ok) out[k] = vr.data;
          else issues.push(...vr.issues);
        }
        return issues.length ? { ok: false, issues } : { ok: true, data: out };
      });
    },
    union: (schemas) => makeSchema((v, p) => {
      const allIssues = [];
      for (const s of schemas) {
        const res = s._validate(v, p);
        if (res.ok) return res;
        allIssues.push(...res.issues);
      }
      return { ok: false, issues: allIssues.length ? allIssues : [{ code: 'invalid_union', path: p, message: 'Invalid union' }] };
    }),
    discriminatedUnion: (key, schemas) => z.union(schemas),
    intersection: (a, b) => makeSchema((v, p) => {
      const ra = a._validate(v, p);
      if (!ra.ok) return ra;
      const rb = b._validate(v, p);
      if (!rb.ok) return rb;
      if (isPlainObject(ra.data) && isPlainObject(rb.data)) return { ok: true, data: Object.assign({}, ra.data, rb.data) };
      return rb;
    }),
    lazy: (getter) => makeSchema((v, p) => getter()._validate(v, p)),
    custom: (pred, msg) => makeSchema((v, p) => (pred(v) ? { ok: true, data: v } : { ok: false, issues: [{ code: 'custom', path: p, message: typeof msg === 'string' ? msg : 'Custom validation failed' }] })),
    coerce: {
      string: () => makeStringSchema([], true),
      number: () => makeNumberSchema([], true),
      boolean: () => makeSchema((v) => ({ ok: true, data: Boolean(v) })),
      date: () => makeSchema((v, p) => {
        const d = new Date(v);
        return Number.isNaN(d.getTime()) ? { ok: false, issues: [{ code: 'invalid_date', path: p, message: 'Invalid date' }] } : { ok: true, data: d };
      }),
    },
  };

`;
