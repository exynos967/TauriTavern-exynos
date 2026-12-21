const path = require('node:path');
const { pathToFileURL } = require('node:url');

const repoRoot = path.resolve(__dirname, '../..');
const srcRoot = path.join(repoRoot, 'src');
const lexerPath = path.join(repoRoot, 'node_modules/es-module-lexer/dist/lexer.js');

let lexerReady;

function getParse() {
  if (!lexerReady) {
    lexerReady = import(pathToFileURL(lexerPath).href).then(async (mod) => {
      await mod.init;
      return mod.parse;
    });
  }
  return lexerReady;
}

/**
 * Rewrites relative/root dynamic `import(...)` calls inside bundled frontend
 * modules to root-relative specifiers marked with `webpackIgnore: true` so the
 * browser resolves them natively (through the runtime importmap when bundled,
 * or on demand for cold/lazy modules) without pulling lazy graphs into the
 * startup bundle.
 */
module.exports = async function preserveNativeDynamicImportLoader(source) {
  const callback = this.async();
  try {
    const parse = await getParse();
    const dir = path.dirname(this.resourcePath);
    const [imports] = parse(source);
    const replacements = [];

    for (const imp of imports) {
      if (imp.d <= -1) {
        continue;
      }

      const rawSlice = source.slice(imp.s, imp.e);
      const callWindow = source.slice(imp.d, Math.min(source.length, imp.e + 48));
      if (callWindow.includes('webpackIgnore')) {
        continue;
      }

      if (imp.n && (imp.n.startsWith('.') || imp.n.startsWith('/'))) {
        const abs = imp.n.startsWith('/')
          ? path.join(srcRoot, imp.n.slice(1))
          : path.resolve(dir, imp.n);
        const rel = path.relative(srcRoot, abs).replace(/\\/g, '/');
        if (!rel.startsWith('..')) {
          replacements.push({
            s: imp.s,
            e: imp.e,
            text: `/* webpackIgnore: true */ ${JSON.stringify(`/${rel}`)}`,
          });
          continue;
        }
      }

      replacements.push({
        s: imp.s,
        e: imp.e,
        text: `/* webpackIgnore: true */ ${rawSlice}`,
      });
    }

    let out = source;
    for (let i = replacements.length - 1; i >= 0; i -= 1) {
      const { s, e, text } = replacements[i];
      out = out.slice(0, s) + text + out.slice(e);
    }

    out = out.replace(
      /new\s+URL\(\s*(['"])(\.[^'"]+)\1\s*,\s*import\.meta\.url\s*\)/g,
      (match, _quote, spec) => {
        const abs = path.resolve(dir, spec);
        const rel = path.relative(srcRoot, abs).replace(/\\/g, '/');
        if (rel.startsWith('..')) {
          return match;
        }
        return `new URL(${JSON.stringify(`/${rel}`)}, globalThis.location?.href || import.meta.url)`;
      },
    );

    callback(null, out);
  } catch (error) {
    callback(error);
  }
};
