// @ts-check

export const OFFLINE_DOM_BODY = `
  // ---------------- Sandbox-Local jQuery ($) ----------------
  const jqListeners = new WeakMap();
  function wrapJq(elements) {
    const arr = Array.from(new Set(elements.filter(Boolean)));
    const api = Object.assign(Object.create($.fn), {
      length: arr.length,
      jquery: '3.7.1-tt-sandbox',
      [Symbol.iterator]() { return arr[Symbol.iterator](); },
      get(i) { return i === undefined ? arr.slice() : arr[i < 0 ? arr.length + i : i]; },
      toArray() { return arr.slice(); },
      eq(i) { const el = arr[i < 0 ? arr.length + i : i]; return wrapJq(el ? [el] : []); },
      first() { return wrapJq(arr.length ? [arr[0]] : []); },
      last() { return wrapJq(arr.length ? [arr[arr.length - 1]] : []); },
      each(fn) { arr.forEach((el, i) => fn.call(el, i, el)); return api; },
      map(fn) { return wrapJq(arr.map((el, i) => fn.call(el, i, el)).flat()); },
      find(sel) {
        const found = [];
        for (const el of arr) if (el.querySelectorAll) found.push(...el.querySelectorAll(sel));
        return wrapJq(found);
      },
      children(sel) {
        const out = [];
        for (const el of arr) {
          for (const ch of el.children || []) if (!sel || ch.matches(sel)) out.push(ch);
        }
        return wrapJq(out);
      },
      parent(sel) {
        const out = [];
        for (const el of arr) if (el.parentElement && (!sel || el.parentElement.matches(sel))) out.push(el.parentElement);
        return wrapJq(out);
      },
      closest(sel) {
        const out = [];
        for (const el of arr) if (el.closest) { const hit = el.closest(sel); if (hit) out.push(hit); }
        return wrapJq(out);
      },
      is(sel) { return arr.some((el) => (typeof sel === 'string' ? Boolean(el.matches && el.matches(sel)) : el === sel)); },
      text(val) {
        if (val === undefined) return arr.map((el) => el.textContent || '').join('');
        arr.forEach((el) => { el.textContent = String(val); });
        return api;
      },
      html(val) {
        if (val === undefined) return arr[0] ? arr[0].innerHTML : undefined;
        arr.forEach((el) => { el.innerHTML = String(val); });
        return api;
      },
      val(v) {
        if (v === undefined) return arr[0] ? arr[0].value : undefined;
        arr.forEach((el) => { el.value = v; });
        return api;
      },
      attr(name, val) {
        if (typeof name === 'object' && name) {
          for (const [k, v] of Object.entries(name)) api.attr(k, v);
          return api;
        }
        if (val === undefined) return arr[0] && arr[0].getAttribute ? arr[0].getAttribute(name) ?? undefined : undefined;
        arr.forEach((el) => { if (el.setAttribute) { if (val === null) el.removeAttribute(name); else el.setAttribute(name, String(val)); } });
        return api;
      },
      removeAttr(name) { arr.forEach((el) => el.removeAttribute && el.removeAttribute(name)); return api; },
      prop(name, val) {
        if (val === undefined) return arr[0] ? arr[0][name] : undefined;
        arr.forEach((el) => { el[name] = val; });
        return api;
      },
      data(name, val) {
        if (name === undefined) return arr[0] ? Object.assign({}, arr[0].dataset) : {};
        if (val === undefined) return arr[0] && arr[0].dataset ? arr[0].dataset[name] : undefined;
        arr.forEach((el) => { if (el.dataset) el.dataset[name] = String(val); });
        return api;
      },
      css(prop, val) {
        if (typeof prop === 'object' && prop) {
          arr.forEach((el) => { if (el.style) Object.assign(el.style, prop); });
          return api;
        }
        if (val === undefined) return arr[0] && typeof getComputedStyle === 'function' ? getComputedStyle(arr[0]).getPropertyValue(prop) : '';
        arr.forEach((el) => { if (el.style) el.style[prop] = String(val); });
        return api;
      },
      addClass(cls) {
        const names = String(cls || '').trim().split(/\\s+/).filter(Boolean);
        arr.forEach((el) => el.classList && el.classList.add(...names));
        return api;
      },
      removeClass(cls) {
        const names = String(cls || '').trim().split(/\\s+/).filter(Boolean);
        arr.forEach((el) => el.classList && el.classList.remove(...names));
        return api;
      },
      toggleClass(cls, force) {
        const names = String(cls || '').trim().split(/\\s+/).filter(Boolean);
        arr.forEach((el) => { if (el.classList) names.forEach((n) => el.classList.toggle(n, force)); });
        return api;
      },
      hasClass(cls) { return arr.some((el) => Boolean(el.classList && el.classList.contains(cls))); },
      show() { arr.forEach((el) => { if (el.style) el.style.display = ''; }); return api; },
      hide() { arr.forEach((el) => { if (el.style) el.style.display = 'none'; }); return api; },
      toggle(force) {
        arr.forEach((el) => {
          if (!el.style) return;
          const hidden = force !== undefined ? !force : el.style.display !== 'none';
          el.style.display = hidden ? 'none' : '';
        });
        return api;
      },
      append(...items) {
        for (const el of arr) {
          for (const item of items) {
            if (typeof item === 'string') el.insertAdjacentHTML('beforeend', item);
            else if (item && item.jquery) item.each((_i, node) => el.appendChild(node));
            else if (item && item.nodeType) el.appendChild(item);
          }
        }
        return api;
      },
      prepend(...items) {
        for (const el of arr) {
          for (const item of items) {
            if (typeof item === 'string') el.insertAdjacentHTML('afterbegin', item);
            else if (item && item.jquery) item.each((_i, node) => el.prepend(node));
            else if (item && item.nodeType) el.prepend(item);
          }
        }
        return api;
      },
      appendTo(target) {
        const targets = $(target).toArray();
        for (let i = 0; i < targets.length; i += 1) {
          const dst = targets[i];
          if (!dst || !dst.appendChild) continue;
          for (const el of arr) dst.appendChild(i === 0 ? el : el.cloneNode(true));
        }
        return api;
      },
      prependTo(target) {
        const targets = $(target).toArray();
        for (let i = 0; i < targets.length; i += 1) {
          const dst = targets[i];
          if (!dst || !dst.prepend) continue;
          for (const el of arr) dst.prepend(i === 0 ? el : el.cloneNode(true));
        }
        return api;
      },
      ready(fn) {
        if (typeof fn === 'function') $(fn);
        return api;
      },
      empty() { arr.forEach((el) => { el.innerHTML = ''; }); return api; },
      remove() { arr.forEach((el) => el.remove && el.remove()); return api; },
      on(events, selOrFn, maybeFn) {
        const delegated = typeof selOrFn === 'string';
        const selector = delegated ? selOrFn : null;
        const fn = delegated ? maybeFn : selOrFn;
        if (typeof fn !== 'function') return api;
        for (const evt of String(events).split(/\\s+/).filter(Boolean)) {
          const [type] = evt.split('.');
          for (const el of arr) {
            const handler = (e) => {
              if (!selector) return fn.call(el, e);
              const hit = e.target && e.target.closest ? e.target.closest(selector) : null;
              if (hit && el.contains(hit)) return fn.call(hit, e);
            };
            let list = jqListeners.get(el);
            if (!list) { list = []; jqListeners.set(el, list); }
            list.push({ evt, type, fn, handler });
            el.addEventListener(type, handler);
          }
        }
        return api;
      },
      off(events, fn) {
        const names = events ? String(events).split(/\\s+/).filter(Boolean) : null;
        for (const el of arr) {
          const list = jqListeners.get(el);
          if (!list) continue;
          const keep = [];
          for (const rec of list) {
            const matchesName = !names || names.some((n) => rec.evt === n || rec.type === n);
            const matchesFn = !fn || rec.fn === fn;
            if (matchesName && matchesFn) el.removeEventListener(rec.type, rec.handler);
            else keep.push(rec);
          }
          jqListeners.set(el, keep);
        }
        return api;
      },
      one(events, fn) {
        const wrapped = function (e) { api.off(events, wrapped); return fn.call(this, e); };
        return api.on(events, wrapped);
      },
      click(fn) { return fn ? api.on('click', fn) : api.trigger('click'); },
      change(fn) { return fn ? api.on('change', fn) : api.trigger('change'); },
      input(fn) { return fn ? api.on('input', fn) : api.trigger('input'); },
      trigger(type, detail) {
        arr.forEach((el) => el.dispatchEvent && el.dispatchEvent(new CustomEvent(type, { bubbles: true, cancelable: true, detail })));
        return api;
      },
    });
    for (let i = 0; i < arr.length; i += 1) api[i] = arr[i];
    return api;
  }
  const VOID_HTML_TAGS = new Set([
    'area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input', 'link', 'meta', 'param', 'source', 'track', 'wbr',
  ]);
  const JQ_PROP_METHODS = new Set(['text', 'html', 'val', 'css', 'data', 'click', 'change', 'input', 'on']);
  function parseHtmlNodes(html) {
    if (typeof document === 'undefined') return [];
    const normalized = String(html).replace(
      /<([a-zA-Z][a-zA-Z0-9:-]*)(\\s(?:"[^"]*"|'[^']*'|[^>"'\\/]|\\/(?!>))*)?\\/>/g,
      (match, tag, attrs = '') => (VOID_HTML_TAGS.has(tag.toLowerCase()) ? match : '<' + tag + attrs + '></' + tag + '>'),
    );
    const tpl = document.createElement('template');
    tpl.innerHTML = normalized;
    return Array.from(tpl.content.childNodes);
  }
  function $(input, context) {
    if (typeof input === 'function') {
      if (typeof document !== 'undefined') {
        if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', () => input.call(document, $), { once: true });
        else queueMicrotask(() => input.call(document, $));
      }
      return wrapJq(typeof document !== 'undefined' ? [document] : []);
    }
    if (!input) return wrapJq([]);
    if (input.jquery) return input;
    if (typeof input === 'string') {
      const trimmed = input.trim();
      if (trimmed.startsWith('<') && typeof document !== 'undefined') {
        const nodes = parseHtmlNodes(trimmed).filter((node) => node.nodeType === 1);
        const wrapped = wrapJq(nodes);
        if (isPlainObject(context)) {
          for (const [k, v] of Object.entries(context)) {
            if (k === 'class') {
              wrapped.addClass(v);
            } else if (JQ_PROP_METHODS.has(k)) {
              if (k === 'on' && isPlainObject(v)) {
                for (const [evt, fn] of Object.entries(v)) wrapped.on(evt, fn);
              } else if (k === 'data' && isPlainObject(v)) {
                for (const [dk, dv] of Object.entries(v)) wrapped.data(dk, dv);
              } else {
                wrapped[k](v);
              }
            } else {
              wrapped.attr(k, v);
            }
          }
        }
        return wrapped;
      }
      const root = (context && context.jquery ? context[0] : context) || (typeof document !== 'undefined' ? document : null);
      if (!root || !root.querySelectorAll) return wrapJq([]);
      return wrapJq(Array.from(root.querySelectorAll(trimmed)));
    }
    if (input.nodeType || input === window) return wrapJq([input]);
    if (typeof input.length === 'number') return wrapJq(Array.from(input));
    return wrapJq([]);
  }
  $.fn = {};
  $.extend = (...args) => {
    const deep = args[0] === true;
    const start = deep ? 1 : 0;
    const target = args[start] || {};
    return deep ? lodash.merge(target, ...args.slice(start + 1)) : Object.assign(target, ...args.slice(start + 1));
  };
  $.each = lodash.forEach;
  $.isPlainObject = isPlainObject;
  $.parseHTML = (data, _context, keepScripts) => {
    if (typeof data !== 'string' || !data) return [];
    const allowScripts = typeof _context === 'boolean' ? _context : Boolean(keepScripts);
    const nodes = parseHtmlNodes(data);
    if (!allowScripts) {
      return nodes.filter((node) => {
        if (node.nodeType === 1 && node.tagName && node.tagName.toLowerCase() === 'script') return false;
        if (node.nodeType === 1 && node.querySelectorAll) {
          for (const s of Array.from(node.querySelectorAll('script'))) s.remove();
        }
        return true;
      });
    }
    return nodes;
  };

  // ---------------- Offline DOMPurify ----------------
  const FORBIDDEN_TAGS = new Set(['script', 'iframe', 'object', 'embed', 'applet', 'base', 'meta', 'link']);
  const URL_ATTRS = new Set(['href', 'src', 'xlink:href', 'action', 'formaction']);
  const DOMPurify = Object.freeze({
    isSupported: true,
    sanitize(dirty, config) {
      const raw = String(dirty ?? '');
      if (typeof document === 'undefined' || !document.createElement) {
        return raw.replace(/<\\s*script\\b[^>]*>[\\s\\S]*?<\\/\\s*script\\s*>/gi, '');
      }
      const forbid = new Set(FORBIDDEN_TAGS);
      if (config && Array.isArray(config.FORBID_TAGS)) config.FORBID_TAGS.forEach((t) => forbid.add(String(t).toLowerCase()));
      if (config && Array.isArray(config.ADD_TAGS)) config.ADD_TAGS.forEach((t) => forbid.delete(String(t).toLowerCase()));
      const allowedTags = config && Array.isArray(config.ALLOWED_TAGS) ? new Set(config.ALLOWED_TAGS.map((t) => String(t).toLowerCase())) : null;
      const allowedAttr = config && Array.isArray(config.ALLOWED_ATTR) ? new Set(config.ALLOWED_ATTR.map((a) => String(a).toLowerCase())) : null;
      const forbidAttr = config && Array.isArray(config.FORBID_ATTR) ? new Set(config.FORBID_ATTR.map((a) => String(a).toLowerCase())) : new Set();

      const tpl = document.createElement('template');
      tpl.innerHTML = raw;
      const walk = (node) => {
        for (const child of Array.from(node.childNodes)) {
          if (child.nodeType !== 1) continue;
          const tag = child.tagName.toLowerCase();
          if (forbid.has(tag) || (allowedTags && !allowedTags.has(tag))) {
            child.remove();
            continue;
          }
          for (const attr of Array.from(child.attributes || [])) {
            const name = attr.name.toLowerCase();
            const val = String(attr.value || '').trim();
            if (name.startsWith('on') || forbidAttr.has(name) || (allowedAttr && !allowedAttr.has(name))) {
              child.removeAttribute(attr.name);
              continue;
            }
            if (URL_ATTRS.has(name) && /^(?:javascript|vbscript|data:\\s*text\\/html)/i.test(val.replace(/[\\x00-\\x20]+/g, ''))) {
              child.removeAttribute(attr.name);
            }
          }
          walk(child);
        }
      };
      walk(tpl.content);
      return tpl.innerHTML;
    },
  });

  if (!('_' in globalThis)) globalThis._ = lodash;
  if (!('YAML' in globalThis)) globalThis.YAML = YAML;
  if (!('z' in globalThis)) globalThis.z = z;
  if (!('zod' in globalThis)) globalThis.zod = z;
  if (!('$' in globalThis)) globalThis.$ = $;
  if (!('jQuery' in globalThis)) globalThis.jQuery = $;
  if (!('DOMPurify' in globalThis)) globalThis.DOMPurify = DOMPurify;
`;
