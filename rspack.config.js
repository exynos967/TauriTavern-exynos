import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { init as initEsModuleLexer, parse as parseEsModule } from 'es-module-lexer';
import ts from 'typescript';
import { bundleStylesheetsWithManifest } from './scripts/build/bundle-css.mjs';

await initEsModuleLexer;

// Get the directory name of the current module
const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const srcRoot = path.resolve(__dirname, 'src');
const preserveDynamicImportLoader = path.resolve(__dirname, 'scripts/build/preserve-native-dynamic-import-loader.cjs');

const REACT_RUNTIME_URL = '/dist/lib.react.bundle.js';
const reactExternals = {
  react: [REACT_RUNTIME_URL, 'React'],
  'react-dom': [REACT_RUNTIME_URL, 'ReactDOM'],
  'react-dom/client': [REACT_RUNTIME_URL, 'ReactDOMClient'],
  'react/jsx-runtime': [REACT_RUNTIME_URL, 'JsxRuntime'],
  'react/jsx-dev-runtime': [REACT_RUNTIME_URL, 'JsxDevRuntime'],
  'react/compiler-runtime': [REACT_RUNTIME_URL, 'ReactCompilerRuntime'],
};

function externalizeHostJsModule({ context, request }, callback) {
  if (
    typeof request !== 'string'
    || !request.endsWith('.js')
    || (!request.startsWith('.') && !request.startsWith('/'))
    || (typeof context === 'string' && context.includes(`${path.sep}node_modules${path.sep}`))
  ) {
    return callback();
  }

  const resolved = request.startsWith('/')
    ? path.resolve(srcRoot, request.slice(1))
    : path.resolve(context, request);
  const rel = path.relative(srcRoot, resolved);
  if (
    !rel
    || rel.startsWith('..')
    || path.isAbsolute(rel)
    || rel.split(path.sep).includes('dist')
    || !fs.existsSync(resolved)
  ) {
    return callback();
  }

  return callback(null, `/${rel.replace(/\\/g, '/')}`);
}

const firstPartyUiExternals = [reactExternals, externalizeHostJsModule];

const cacheBuildDependencies = [
  'rspack.config.js',
  'package.json',
  'pnpm-lock.yaml',
].map(resolveRepoPath);

function resolveRepoPath(file) {
  return path.resolve(__dirname, file);
}

function createCache(mode, name) {
  if (mode === 'development') {
    return { type: 'memory' };
  }

  return {
    type: 'persistent',
    buildDependencies: cacheBuildDependencies,
    storage: {
      type: 'filesystem',
      directory: path.resolve(__dirname, '.cache/rspack', name),
    },
  };
}

const sharedResolve = {
  extensions: ['.tsx', '.ts', '.js'],
  alias: {
    '/lib.js': path.resolve(__dirname, 'src/lib.js'),
    '/script.js': path.resolve(__dirname, 'src/script.js'),
    '/scripts': path.resolve(__dirname, 'src/scripts'),
  },
  fallback: {
    "path": false,
    "fs": false,
    "crypto": false,
    "stream": false,
    "buffer": false,
    "util": false,
    "assert": false,
    "os": false,
    "http": false,
    "https": false,
    "url": false
  }
};

const sharedOptimization = {
  moduleIds: 'deterministic',
  chunkIds: 'deterministic',
};

const sharedPerformance = {
  hints: false,
  maxEntrypointSize: 5120000,
  maxAssetSize: 5120000
};

const sharedStats = {
  preset: 'normal',
  assets: true,
  chunks: true,
  modules: true,
  entrypoints: true,
  timings: true,
  builtAt: true,
  logging: 'warn',
  cachedAssets: false,
  cachedModules: false,
  chunkModules: false,
  assetsSort: '!size',
  modulesSort: '!size',
  assetsSpace: 20,
  modulesSpace: 20,
};

function createReactModule(development, reactCompiler = false) {
  return {
    rules: [
      {
        test: /\.tsx?$/,
        exclude: /node_modules/,
        type: 'javascript/auto',
        use: {
          loader: 'builtin:swc-loader',
          options: {
            detectSyntax: 'auto',
            jsc: {
              transform: {
                reactCompiler,
                react: {
                  development,
                  runtime: 'automatic',
                },
              },
            },
          },
        },
      },
    ],
  };
}

function createSharedConfig(mode, name) {
  return {
    name,
    mode,
    bail: mode === 'production',
    target: ['web', 'es2020'],
    cache: createCache(mode, name),
    resolve: sharedResolve,
    optimization: sharedOptimization,
    performance: sharedPerformance,
    stats: sharedStats,
  };
}

function createFirstPartyUiConfig(mode, { name, entry, outDir, reactCompiler = false, withCss = false }) {
  const development = mode === 'development';
  const reactModule = createReactModule(development, reactCompiler);
  return {
    ...createSharedConfig(mode, name),
    dependencies: ['vendor-libs'],
    externalsType: 'module',
    externals: firstPartyUiExternals,
    entry,
    output: {
      filename: '[name].bundle.js',
      chunkFilename: 'chunks/[name].bundle.js',
      ...(withCss ? { cssFilename: '[name].bundle.css' } : {}),
      path: path.resolve(__dirname, outDir),
      module: true,
      library: { type: 'module' },
      clean: true,
    },
    module: withCss
      ? { rules: [...reactModule.rules, { test: /\.css$/, type: 'css' }] }
      : reactModule,
  };
}

export function createRspackConfigs(mode = 'production') {
  const coreConfig = {
    ...createSharedConfig(mode, 'vendor-libs'),
    resolve: {
      ...sharedResolve,
      alias: {
        ...sharedResolve.alias,
        'lodash-es': 'lodash',
        // Handlebars only requires `source-map` for Node precompilation; omit it from browser bundles.
        'source-map': false,
      },
    },
    entry: {
      'lib.core': './src/lib-bundle-core.js',
      'lib.optional': './src/lib-bundle-optional.js',
      'lib.editor': './src/lib-bundle-editor.js',
      'lib.react': './src/lib-bundle-react.js',
    },
    output: {
      filename: '[name].bundle.js',
      path: path.resolve(__dirname, 'src/dist'),
      module: true,
      clean: true,
      library: {
        type: 'module'
      }
    },
  };

  const appCoreConfig = createAppCoreConfig(mode);
  const regexWorkerConfig = {
    ...createSharedConfig(mode, 'regex-worker'),
    dependencies: ['vendor-libs'],
    target: ['webworker', 'es2020'],
    entry: {
      'v8-regex-worker': './src/scripts/tauri/regex/v8-regex-worker.js',
    },
    output: {
      filename: '[name].bundle.js',
      path: path.resolve(__dirname, 'src/dist/workers'),
      module: true,
      clean: true,
    },
  };

  return [
    coreConfig,
    appCoreConfig,
    regexWorkerConfig,
    createFirstPartyUiConfig(mode, {
      name: 'agent-system',
      entry: { index: './src/scripts/extensions/agent-system/src/index.tsx' },
      outDir: 'src/scripts/extensions/agent-system/dist',
      reactCompiler: true,
    }),
    createFirstPartyUiConfig(mode, {
      name: 'mcp-manager',
      entry: { index: './src/scripts/extensions/mcp-manager/src/index.tsx' },
      outDir: 'src/scripts/extensions/mcp-manager/dist',
    }),
    createFirstPartyUiConfig(mode, {
      name: 'in-app-agent',
      entry: { index: './src/scripts/extensions/in-app-agent/src/index.ts' },
      outDir: 'src/scripts/extensions/in-app-agent/dist',
      reactCompiler: true,
      withCss: true,
    }),
    createFirstPartyUiConfig(mode, {
      name: 'tauritavern-settings',
      entry: {
        settings: './src/scripts/tauri/setting/settings-app/SettingsApp.tsx',
        'dev-logs': './src/scripts/tauri/setting/dev-logs-app/DevLogsApp.tsx',
        'request-inspector': './src/scripts/tauri/setting/request-inspector-app/RequestInspectorApp.tsx',
        'world-info-engine': './src/scripts/tauri/setting/world-info-engine-app/WorldInfoEngineApp.tsx',
        sync: './src/scripts/tauri/setting/sync-app/index.ts',
        'web-storage': './src/scripts/tauri/setting/web-storage-app/WebStorageApp.tsx',
        'script-manager': './src/scripts/tauri/setting/script-manager-app/ScriptManagerApp.tsx',
        'script-action-bar': './src/scripts/tauri/ui/tavern-helper/mountScriptActionBar.tsx',
      },
      outDir: 'src/scripts/tauri/setting/dist',
    }),
  ];
}

function collectStaticEsmGraph(entryRel) {
  const visited = new Set();
  const stack = [entryRel];
  while (stack.length > 0) {
    const rel = stack.pop();
    if (visited.has(rel) || rel === 'lib.js' || rel.startsWith('dist/')) {
      continue;
    }
    const abs = path.join(srcRoot, rel);
    if (!fs.existsSync(abs) || fs.statSync(abs).isDirectory()) {
      continue;
    }
    visited.add(rel);
    const source = fs.readFileSync(abs, 'utf8');
    let imports = [];
    try {
      [imports] = parseEsModule(source);
    } catch {
      continue;
    }
    for (const imp of imports) {
      if (imp.d > -1 || !imp.n || (!imp.n.startsWith('.') && !imp.n.startsWith('/'))) {
        continue;
      }
      const targetAbs = imp.n.startsWith('/')
        ? path.join(srcRoot, imp.n.slice(1))
        : path.resolve(path.dirname(abs), imp.n);
      const targetRel = path.relative(srcRoot, targetAbs).replace(/\\/g, '/');
      if (!targetRel.startsWith('..')) {
        stack.push(targetRel);
      }
    }
  }
  return visited;
}

function walkFrontendSourceFiles(dir) {
  const files = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const fullPath = path.join(dir, entry.name);
    const rel = path.relative(srcRoot, fullPath).replace(/\\/g, '/');
    if (entry.isDirectory()) {
      if (
        entry.name === 'dist'
        || entry.name === '__tests__'
        || entry.name === 'node_modules'
        || rel === 'lib'
      ) {
        continue;
      }
      files.push(...walkFrontendSourceFiles(fullPath));
      continue;
    }
    if (!entry.isFile()) {
      continue;
    }
    if (/\.(?:test|spec)\.(?:[cm]?js|tsx?)$/i.test(entry.name) || /\.d\.ts$/i.test(entry.name)) {
      continue;
    }
    if (/\.(?:[cm]?js|tsx?)$/i.test(entry.name)) {
      files.push(rel);
    }
  }
  return files;
}

function resolveImportTargetRel(fromRel, specifier, bundledSet) {
  if (!specifier || (!specifier.startsWith('.') && !specifier.startsWith('/'))) {
    return null;
  }
  const cleanSpec = specifier.split(/[?#]/)[0];
  if (!cleanSpec) {
    return null;
  }
  const abs = cleanSpec.startsWith('/')
    ? path.join(srcRoot, cleanSpec.slice(1))
    : path.resolve(path.dirname(path.join(srcRoot, fromRel)), cleanSpec);
  const rel = path.relative(srcRoot, abs).replace(/\\/g, '/');
  if (rel.startsWith('..')) {
    return null;
  }
  if (bundledSet.has(rel)) {
    return rel;
  }
  if (!path.extname(rel) && bundledSet.has(`${rel}.js`)) {
    return `${rel}.js`;
  }
  return null;
}

function extractFileImportReferences(rel) {
  const abs = path.join(srcRoot, rel);
  const source = fs.readFileSync(abs, 'utf8');
  const refs = [];

  if (/\.tsx?$/i.test(rel)) {
    const sourceFile = ts.createSourceFile(rel, source, ts.ScriptTarget.Latest, true);
    const constStrings = new Map();
    const visit = (node) => {
      if (ts.isVariableDeclaration(node) && ts.isIdentifier(node.name) && node.initializer) {
        const isConst = ts.isVariableDeclarationList(node.parent)
          && Boolean(node.parent.flags & ts.NodeFlags.Const);
        if (
          isConst
          && (ts.isStringLiteral(node.initializer) || ts.isNoSubstitutionTemplateLiteral(node.initializer))
        ) {
          constStrings.set(node.name.text, node.initializer.text);
        }
      }

      if (
        (ts.isImportDeclaration(node) || ts.isExportDeclaration(node))
        && node.moduleSpecifier
        && ts.isStringLiteral(node.moduleSpecifier)
      ) {
        const isTypeOnly = (ts.isImportDeclaration(node) && Boolean(node.importClause?.isTypeOnly))
          || (ts.isExportDeclaration(node) && node.isTypeOnly);
        if (!isTypeOnly) {
          refs.push({ specifier: node.moduleSpecifier.text, dynamic: false });
        }
      } else if (
        ts.isCallExpression(node)
        && node.expression.kind === ts.SyntaxKind.ImportKeyword
        && node.arguments.length >= 1
      ) {
        const arg = node.arguments[0];
        if (ts.isStringLiteral(arg) || ts.isNoSubstitutionTemplateLiteral(arg)) {
          refs.push({ specifier: arg.text, dynamic: true });
        } else if (ts.isIdentifier(arg) && constStrings.has(arg.text)) {
          refs.push({ specifier: constStrings.get(arg.text), dynamic: true });
        }
      }

      ts.forEachChild(node, visit);
    };
    visit(sourceFile);
    return refs;
  }

  let imports = [];
  try {
    [imports] = parseEsModule(source);
  } catch {
    return refs;
  }
  for (const imp of imports) {
    if (imp.n) {
      refs.push({ specifier: imp.n, dynamic: imp.d > -1 });
    }
  }

  if (rel === 'init.js') {
    for (const match of source.matchAll(/\bimportWithRetry\(\s*(['"])([^'"]+)\1/g)) {
      refs.push({ specifier: match[2], dynamic: true });
    }
  }

  return refs;
}

function collectExternalEntrySet(bundledSet) {
  const externalEntries = new Set();
  // Installed extensions cannot participate in the build-time reference scan.
  for (const rel of bundledSet) {
    if (!rel.startsWith('tauri/') && !rel.startsWith('scripts/tauri/') && !rel.startsWith('scripts/tauritavern/')) {
      externalEntries.add(rel);
    }
  }

  for (const rel of walkFrontendSourceFiles(srcRoot)) {
    const insideBundle = bundledSet.has(rel);
    for (const ref of extractFileImportReferences(rel)) {
      const targetRel = resolveImportTargetRel(rel, ref.specifier, bundledSet);
      if (!targetRel) {
        continue;
      }
      if (!insideBundle || ref.dynamic) {
        externalEntries.add(targetRel);
      }
    }
  }

  return [...externalEntries].sort();
}

function createAppCoreConfig(mode) {
  const tauriGraph = collectStaticEsmGraph('tauri-main.js');
  const scriptGraph = collectStaticEsmGraph('script.js');
  const sharedSet = new Set([...tauriGraph].filter((file) => scriptGraph.has(file)));
  const tauriOnlySet = new Set([...tauriGraph].filter((file) => !scriptGraph.has(file)));
  const scriptOnlySet = new Set([...scriptGraph].filter((file) => !tauriGraph.has(file)));
  const bundledSet = new Set([...tauriGraph, ...scriptGraph]);
  const allBundledJs = [...bundledSet].sort();
  const externalEntries = collectExternalEntrySet(bundledSet);

  const entries = {};
  const importMapEntries = {};
  for (const rel of externalEntries) {
    const entryName = rel.replace(/\.js$/, '');
    entries[entryName] = `./${path.posix.join('src', rel)}`;
    importMapEntries[`/${rel}`] = `/dist/app/${rel}`;
  }

  const writeImportMapPlugin = {
    name: 'TauriTavernAppImportMapPlugin',
    apply(compiler) {
      compiler.hooks.afterEmit.tap('TauriTavernAppImportMapPlugin', () => {
        fs.rmSync(path.resolve(__dirname, 'src/dist/app-importmap.js'), { force: true });

        const importMapJson = `${JSON.stringify({ imports: importMapEntries }, null, 2)}\n`;
        fs.writeFileSync(path.resolve(__dirname, 'src/dist/app-importmap.json'), importMapJson, 'utf8');

        const fontsIconsBundle = bundleStylesheetsWithManifest([
          'webfonts/NotoSans/stylesheet.css',
          'webfonts/NotoSansMono/stylesheet.css',
          'css/fontawesome.min.css',
          'css/solid.min.css',
          'css/brands.min.css',
        ], srcRoot);
        fs.writeFileSync(path.resolve(__dirname, 'src/dist/fonts-icons.bundle.css'), fontsIconsBundle.css, 'utf8');

        const appStylesBundle = bundleStylesheetsWithManifest([
          'css/toastr.min.css',
          'style.css',
          'css/st-tailwind.css',
          'css/rm-groups.css',
          'css/group-avatars.css',
          'css/toggle-dependent.css',
          'css/world-info.css',
          'css/extensions-panel.css',
          'css/select2-overrides.css',
          'css/mobile-styles.css',
          'css/macros.css',
          'css/tauritavern-oled-background.css',
          'css/tauritavern-drawer-bar.css',
          'scripts/tauri/ui/tokens.css',
        ], srcRoot);
        fs.writeFileSync(path.resolve(__dirname, 'src/dist/app-styles.bundle.css'), appStylesBundle.css, 'utf8');

        const bundledCss = [...new Set([...fontsIconsBundle.files, ...appStylesBundle.files])].sort();
        const manifestJson = `${JSON.stringify({ bundledJs: allBundledJs, bundledCss }, null, 2)}\n`;
        fs.writeFileSync(path.resolve(__dirname, 'src/dist/app-bundled-manifest.json'), manifestJson, 'utf8');
      });
    },
  };

  return {
    ...createSharedConfig(mode, 'app-core'),
    dependencies: ['vendor-libs'],
    stats: 'errors-warnings',
    resolve: {
      ...sharedResolve,
      alias: {
        ...sharedResolve.alias,
        '/tauri': path.resolve(__dirname, 'src/tauri'),
      },
    },
    entry: entries,
    externalsType: 'module',
    externals: [
      ({ context, request }, callback) => {
        if (typeof request !== 'string') {
          return callback();
        }
        const abs = request.startsWith('/')
          ? path.join(srcRoot, request.slice(1))
          : (request.startsWith('.') ? path.resolve(context, request) : null);
        if (!abs) {
          return callback();
        }
        const rel = path.relative(srcRoot, abs).replace(/\\/g, '/');
        if (rel === 'lib.js' || rel.startsWith('dist/')) {
          return callback(null, `/${rel}`);
        }
        return callback();
      },
    ],
    module: {
      rules: [
        {
          test: /\.js$/,
          include: srcRoot,
          use: [{ loader: preserveDynamicImportLoader }],
        },
      ],
    },
    output: {
      path: path.resolve(__dirname, 'src/dist/app'),
      filename: '[name].js',
      chunkFilename: '_chunks/[name].js',
      module: true,
      library: {
        type: 'modern-module',
      },
      clean: true,
    },
    optimization: {
      ...sharedOptimization,
      concatenateModules: true,
      avoidEntryIife: true,
      runtimeChunk: 'single',
      splitChunks: {
        chunks: 'all',
        minSize: 0,
        maxInitialRequests: Infinity,
        maxAsyncRequests: Infinity,
        cacheGroups: {
          default: false,
          defaultVendors: false,
          sharedCore: {
            name: 'shared-core',
            priority: 30,
            enforce: true,
            test(module) {
              const res = module.resource;
              if (!res) return false;
              return sharedSet.has(path.relative(srcRoot, res).replace(/\\/g, '/'));
            },
          },
          tauriMainCore: {
            name: 'tauri-main-core',
            priority: 20,
            enforce: true,
            test(module) {
              const res = module.resource;
              if (!res) return false;
              return tauriOnlySet.has(path.relative(srcRoot, res).replace(/\\/g, '/'));
            },
          },
          appMainCore: {
            name: 'app-main-core',
            priority: 10,
            enforce: true,
            test(module) {
              const res = module.resource;
              if (!res) return false;
              return scriptOnlySet.has(path.relative(srcRoot, res).replace(/\\/g, '/'));
            },
          },
        },
      },
    },
    plugins: [writeImportMapPlugin],
  };
}

export default (_env, argv = {}) => createRspackConfigs(argv.mode ?? 'production');
