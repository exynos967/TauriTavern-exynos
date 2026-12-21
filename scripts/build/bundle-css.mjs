import fs from 'node:fs';
import path from 'node:path';
import postcss from 'postcss';

/**
 * Resolves relative `url(...)` values inside CSS declarations to root-relative
 * paths anchored at `srcRoot`, preserving data/http/https/hash/root URLs.
 *
 * @param {string} value
 * @param {string} fileDir
 * @param {string} srcRoot
 * @returns {string}
 */
function rewriteUrls(value, fileDir, srcRoot) {
  if (!value || !value.includes('url(')) {
    return value;
  }
  return value.replace(/url\(\s*(['"]?)([^)'"]+)\1\s*\)/gi, (match, quote, rawUrl) => {
    const trimmed = rawUrl.trim();
    if (
      !trimmed
      || trimmed.startsWith('/')
      || trimmed.startsWith('#')
      || /^(?:data|http|https|blob):/i.test(trimmed)
    ) {
      return match;
    }
    const hashIdx = trimmed.indexOf('#');
    const queryIdx = trimmed.indexOf('?');
    let cut = trimmed.length;
    if (hashIdx !== -1) cut = Math.min(cut, hashIdx);
    if (queryIdx !== -1) cut = Math.min(cut, queryIdx);
    const filePart = trimmed.slice(0, cut);
    const suffix = trimmed.slice(cut);
    const resolved = path.resolve(fileDir, filePart);
    const rel = path.relative(srcRoot, resolved).replace(/\\/g, '/');
    if (rel.startsWith('..')) {
      return match;
    }
    const q = quote || '';
    return `url(${q}/${rel}${suffix}${q})`;
  });
}

/**
 * Parses an `@import` parameter string into `{ target, media }`.
 *
 * @param {string} params
 * @returns {{ target: string, media: string } | null}
 */
function parseImportParams(params) {
  const match = params.trim().match(/^(?:url\(\s*)?(?:['"]([^'"]+)['"]|([^\s)'"]+))(?:\s*\))?(?:\s+(.*))?$/i);
  if (!match) {
    return null;
  }
  const target = (match[1] || match[2] || '').trim();
  const media = (match[3] || '').trim();
  return target ? { target, media } : null;
}

/**
 * Recursively flattens a CSS file and its `@import` tree into a single PostCSS Root.
 *
 * @param {string} absFilePath
 * @param {string} srcRoot
 * @param {Set<string>} visited
 * @returns {import('postcss').Root}
 */
function flattenCssFile(absFilePath, srcRoot, visited) {
  const normalized = path.resolve(absFilePath);
  if (visited.has(normalized)) {
    return postcss.root();
  }
  visited.add(normalized);

  const source = fs.readFileSync(normalized, 'utf8');
  const root = postcss.parse(source, { from: normalized });
  const fileDir = path.dirname(normalized);

  root.walkAtRules('charset', (rule) => {
    rule.remove();
  });

  root.walkDecls((decl) => {
    if (decl.value.includes('url(')) {
      decl.value = rewriteUrls(decl.value, fileDir, srcRoot);
    }
  });

  const imports = [];
  root.walkAtRules('import', (rule) => {
    imports.push(rule);
  });

  for (const rule of imports) {
    const parsed = parseImportParams(rule.params);
    if (!parsed) {
      continue;
    }
    if (/^(?:http|https):/i.test(parsed.target)) {
      continue;
    }
    const targetAbs = parsed.target.startsWith('/')
      ? path.join(srcRoot, parsed.target.slice(1))
      : path.resolve(fileDir, parsed.target);
    if (!fs.existsSync(targetAbs)) {
      throw new Error(`bundle-css: missing @import target ${parsed.target} from ${normalized}`);
    }

    const childRoot = flattenCssFile(targetAbs, srcRoot, visited);
    if (parsed.media) {
      const mediaRule = postcss.atRule({ name: 'media', params: parsed.media });
      mediaRule.append(childRoot.nodes);
      rule.replaceWith(mediaRule);
    } else {
      rule.replaceWith(childRoot.nodes);
    }
  }

  return root;
}

/**
 * Flattens a list of entry stylesheets (relative to `srcRoot`) into a single CSS string
 * along with the sorted list of all visited CSS file paths relative to `srcRoot`.
 *
 * @param {string[]} entryRelPaths
 * @param {string} srcRoot
 * @returns {{ css: string, files: string[] }}
 */
export function bundleStylesheetsWithManifest(entryRelPaths, srcRoot) {
  const visited = new Set();
  const combined = postcss.root();
  for (const rel of entryRelPaths) {
    const abs = path.join(srcRoot, rel);
    const child = flattenCssFile(abs, srcRoot, visited);
    combined.append(child.nodes);
  }
  combined.walkComments((comment) => {
    comment.remove();
  });
  combined.walkRules((rule) => {
    rule.raws.before = '';
    rule.raws.between = '';
    rule.raws.after = '';
    rule.raws.semicolon = false;
    rule.selector = rule.selector.replace(/\s*,\s*/g, ',').replace(/\s+/g, ' ').trim();
  });
  combined.walkAtRules((atRule) => {
    atRule.raws.before = '';
    atRule.raws.between = '';
    atRule.raws.after = '';
    if (atRule.params) {
      atRule.raws.afterName = ' ';
      atRule.params = atRule.params.replace(/\s+/g, ' ').trim();
    }
  });
  combined.walkDecls((decl) => {
    decl.raws.before = '';
    decl.raws.between = ':';
    decl.raws.important = decl.important ? '!important' : undefined;
  });
  const files = [...visited]
    .map((abs) => path.relative(srcRoot, abs).replace(/\\/g, '/'))
    .sort();
  return {
    css: `@charset "UTF-8";\n${combined.toString()}\n`,
    files,
  };
}

/**
 * Flattens a list of entry stylesheets (relative to `srcRoot`) into a single CSS string.
 *
 * @param {string[]} entryRelPaths
 * @param {string} srcRoot
 * @returns {string}
 */
export function bundleStylesheets(entryRelPaths, srcRoot) {
  return bundleStylesheetsWithManifest(entryRelPaths, srcRoot).css;
}
