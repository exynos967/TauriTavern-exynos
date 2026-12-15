import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { init as initEsModuleLexer, parse as parseEsModule } from 'es-module-lexer';
import { bundleStylesheets } from './scripts/build/bundle-css.mjs';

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

export function createRspackConfigs(mode = 'production') {
  const development = mode === 'development';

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

  const agentSystemConfig = {
    ...createSharedConfig(mode, 'agent-system'),
    dependencies: ['vendor-libs'],
    externalsType: 'module',
    externals: firstPartyUiExternals,
    entry: {
      index: './src/scripts/extensions/agent-system/src/index.tsx',
    },
    output: {
      filename: '[name].bundle.js',
      path: path.resolve(__dirname, 'src/scripts/extensions/agent-system/dist'),
      module: true,
      library: {
        type: 'module'
      },
      clean: true,
    },
    module: createReactModule(development, true),
  };

  const mcpManagerConfig = {
    ...createSharedConfig(mode, 'mcp-manager'),
    dependencies: ['vendor-libs'],
    externalsType: 'module',
    externals: firstPartyUiExternals,
    entry: {
      index: './src/scripts/extensions/mcp-manager/src/index.tsx',
    },
    output: {
      filename: '[name].bundle.js',
      path: path.resolve(__dirname, 'src/scripts/extensions/mcp-manager/dist'),
      module: true,
      library: {
        type: 'module'
      },
      clean: true,
    },
    module: createReactModule(development),
  };

  const inAppAgentConfig = {
    ...createSharedConfig(mode, 'in-app-agent'),
    dependencies: ['vendor-libs'],
    externalsType: 'module',
    externals: firstPartyUiExternals,
    entry: {
      index: './src/scripts/extensions/in-app-agent/src/index.ts',
    },
    output: {
      filename: '[name].bundle.js',
      cssFilename: '[name].bundle.css',
      path: path.resolve(__dirname, 'src/scripts/extensions/in-app-agent/dist'),
      module: true,
      library: {
        type: 'module'
      },
      clean: true,
    },
    module: {
      rules: [
        ...createReactModule(development, true).rules,
        { test: /\.css$/, type: 'css' },
      ],
    },
  };

  const tauriTavernSettingsConfig = {
    ...createSharedConfig(mode, 'tauritavern-settings'),
    dependencies: ['vendor-libs'],
    externalsType: 'module',
    externals: firstPartyUiExternals,
    entry: {
      settings: './src/scripts/tauri/setting/settings-app/SettingsApp.tsx',
      'dev-logs': './src/scripts/tauri/setting/dev-logs-app/DevLogsApp.tsx',
      'request-inspector': './src/scripts/tauri/setting/request-inspector-app/RequestInspectorApp.tsx',
      sync: './src/scripts/tauri/setting/sync-app/index.ts',
      'web-storage': './src/scripts/tauri/setting/web-storage-app/WebStorageApp.tsx',
    },
    output: {
      filename: '[name].bundle.js',
      path: path.resolve(__dirname, 'src/scripts/tauri/setting/dist'),
      module: true,
      library: {
        type: 'module'
      },
      clean: true,
    },
    module: createReactModule(development),
  };

  return [coreConfig, appCoreConfig, agentSystemConfig, mcpManagerConfig, inAppAgentConfig, tauriTavernSettingsConfig];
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

function createAppCoreConfig(mode) {
  const tauriGraph = collectStaticEsmGraph('tauri-main.js');
  const scriptGraph = collectStaticEsmGraph('script.js');
  const sharedSet = new Set([...tauriGraph].filter((file) => scriptGraph.has(file)));
  const tauriOnlySet = new Set([...tauriGraph].filter((file) => !scriptGraph.has(file)));
  const scriptOnlySet = new Set([...scriptGraph].filter((file) => !tauriGraph.has(file)));
  const allGraph = [...new Set([...tauriGraph, ...scriptGraph])].sort();

  const entries = {};
  const importMapEntries = {};
  for (const rel of allGraph) {
    const entryName = rel.replace(/\.js$/, '');
    entries[entryName] = `./${path.posix.join('src', rel)}`;
    importMapEntries[`/${rel}`] = `/dist/app/${rel}`;
  }

  const writeImportMapPlugin = {
    name: 'TauriTavernAppImportMapPlugin',
    apply(compiler) {
      compiler.hooks.afterEmit.tap('TauriTavernAppImportMapPlugin', () => {
        const importMapPayload = JSON.stringify({ imports: importMapEntries });
        const scriptBody = [
          '// Generated by rspack.config.js (app-core). Do not edit manually.',
          '(() => {',
          '  if (typeof document === "undefined") return;',
          '  const s = document.createElement("script");',
          '  s.type = "importmap";',
          `  s.textContent = ${JSON.stringify(importMapPayload)};`,
          '  (document.currentScript?.parentNode || document.head || document.documentElement).appendChild(s);',
          '})();',
          '',
        ].join('\n');
        fs.writeFileSync(path.resolve(__dirname, 'src/dist/app-importmap.js'), scriptBody, 'utf8');

        const fontsIconsCss = bundleStylesheets([
          'webfonts/NotoSans/stylesheet.css',
          'webfonts/NotoSansMono/stylesheet.css',
          'css/fontawesome.min.css',
          'css/solid.min.css',
          'css/brands.min.css',
        ], srcRoot);
        fs.writeFileSync(path.resolve(__dirname, 'src/dist/fonts-icons.bundle.css'), fontsIconsCss, 'utf8');

        const appStylesCss = bundleStylesheets([
          'css/toastr.min.css',
          'style.css',
          'css/st-tailwind.css',
          'css/rm-groups.css',
          'css/group-avatars.css',
          'css/toggle-dependent.css',
          'css/extensions-panel.css',
          'css/select2-overrides.css',
          'css/mobile-styles.css',
          'css/macros.css',
          'css/tauritavern-oled-background.css',
          'css/tauritavern-drawer-bar.css',
        ], srcRoot);
        fs.writeFileSync(path.resolve(__dirname, 'src/dist/app-styles.bundle.css'), appStylesCss, 'utf8');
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
