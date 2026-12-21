import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const srcRoot = path.resolve(__dirname, 'src');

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
  fallback: {
    path: false,
    fs: false,
    crypto: false,
    stream: false,
    buffer: false,
    util: false,
    assert: false,
    os: false,
    http: false,
    https: false,
    url: false,
  },
};

const sharedOptimization = {
  moduleIds: 'deterministic',
  chunkIds: 'deterministic',
};

const sharedPerformance = {
  hints: false,
  maxEntrypointSize: 5120000,
  maxAssetSize: 5120000,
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
  const vendorLibsConfig = {
    ...createSharedConfig(mode, 'vendor-libs'),
    entry: {
      'lib.react': './src/lib-bundle-react.js',
    },
    output: {
      filename: '[name].bundle.js',
      path: path.resolve(__dirname, 'src/dist'),
      module: true,
      clean: true,
      library: {
        type: 'module',
      },
    },
  };

  return [
    vendorLibsConfig,
    createFirstPartyUiConfig(mode, {
      name: 'native-shell',
      entry: {
        'native-shell': './src/scripts/tauri/ui/native-shell/index.tsx',
      },
      outDir: 'src/scripts/tauri/ui/native-shell/dist',
      reactCompiler: true,
      withCss: true,
    }),
  ];
}

export default (_env, argv = {}) => createRspackConfigs(argv.mode ?? 'production');
