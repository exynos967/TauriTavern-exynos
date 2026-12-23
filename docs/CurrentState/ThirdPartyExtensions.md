# 扩展加载与宿主资源桥

本文档记录 **当前已经落地** 的扩展加载边界与浏览器资源桥实现。

第三方 SillyTavern JS 扩展在主页面运行，与 `tt-sandbox` 交互卡片使用不同的 CSP。安装前显示第三方代码告警；iOS 策略独立控制发现和管理。安全模式重置设置时禁用已安装的第三方扩展。

## 1. 发现与激活

1. 宿主就绪后，`src/scripts/extensions.js` 通过 `hostInvoke('get_extensions')` 发现 `system`、`local` 和 `global` 扩展，同名第三方扩展优先使用 `local`。
2. `extensions-ipc.js` 直连安装、更新、删除、版本、分支、切换和移动命令。写操作通过宿主策略失效发现缓存。
3. 先加载内置扩展。启用聊天虚拟化时，在首屏前激活必需的渲染器与 `hooks.chatSurface`，检查冲突和 participant 注册。其余第三方扩展在抽屉与依赖就绪后延迟激活，等待初始聊天加载后刷新正文。
4. 资源路径由 `src/scripts/extensions/runtime/resource-paths.js` 统一规范化为 `/scripts/extensions/<name>/<path>`，脚本与样式由 `src/scripts/extensions/runtime/asset-loader.js` 以原生 `<script type="module">` 与 `<link rel="stylesheet">` 注入。
5. `js` / `css` 字段显式接受 `string` 或单元素 `string[]`；不为多元素数组建立新的加载顺序语义。

额外兼容层：

- `src/lib.js` 会把常用基础库（包括 `window._`）挂到 `window`。
- `src/tauri/main/compat/mobile/mobile-runtime-compat.js` 负责旧 WebView 缺失 JS API 的 polyfills（仅 Tauri mobile）。
- Android/iOS 原生内容视口避让系统栏和停靠键盘，面板与 iframe 按普通视口排版，见 [MobileStyleAdaptation.md](MobileStyleAdaptation.md)。

## 2. 原生能力与委派

`extensions.js` 统一判定代码渲染与提示词模板的委派状态。`code_render` 迁移到 v2 时一次性恢复旧版默认关闭的预览，之后保留用户开关。第三方渲染器接管代码块时仅抑制原生预览；启用 ST-Prompt-Template 时生成、预览与输出副作用跳过原生 EJS。原生 TavernHelper、`Scoped Script Runtime` 与内置 `Script Manager` 已退役，用户脚本、MVU 与酒馆助手扩展 API 统一交由第三方 `JS-Slash-Runner` 承载。

- **提示词模板（轻量原生 `PromptTemplateService`）**：由 Rust QuickJS 异步 EJS 引擎（`tt-adapter-prompt-template`）原生执行，无页面 DOM 依赖；安装并启用第三方 `ST-Prompt-Template` 时自动委派跳过。
- **楼层交互卡片（内置 `code-render`）**：默认使用禁止 `allow-same-origin` 的 `tt-sandbox` 隔离预览，与 `ChatSurface` 虚拟化协同（见 [ChatSurface.md](../API/ChatSurface.md)）。用户确认脚本 SHA-256 后，在本设备改用同源 `srcdoc`，同摘要楼层同步切换；撤销或脚本变化后恢复隔离。外部脚本的摘要涵盖引用地址及完整性属性，不包含远端响应内容。安装并启用 `JS-Slash-Runner` 或小白X 代码块渲染时自动委派抑制原生预览。
- **后台脚本、MVU 与酒馆助手脚本生态**：已退役原生 `Scoped Script Runtime` 与内置 `Script Manager`，需要全局/预设/角色脚本与 MVU 时直接安装第三方 `JS-Slash-Runner` 扩展运行。
- **外部工具与工作流**：通过 MCP（[API/MCP.md](../API/MCP.md)）与 Skills（[API/Skill.md](../API/Skill.md)）接入。

## 3. 浏览器原生宿主资源端点与开发态资源桥

已落地的浏览器资源契约继续由 Host Resource Service 提供：

- 第三方静态资源：`/scripts/extensions/third-party/<folder>/<path>`，旧 WebView 可通过 `?ttCompat=layer` 获取展平后的 CSS。
- 用户样式覆盖：`/css/user.css`
- 头像与缩略图：`/thumbnail`、`/characters/*`、`/User Avatars/*`
- 用户静态资源：`/backgrounds/*`、`/assets/*`、`/user/images/*`、`/user/files/*`

### 3.1 生产/打包运行时

- `src-tauri/crates/tauritavern/src/lib.rs` 在主窗口安装 `on_web_resource_request`
- `src-tauri/crates/tt-application/src/services/host_resource_service/user_css.rs` 处理 `/css/user.css`
- `src-tauri/crates/tt-application/src/services/host_resource_service/thumbnail.rs` 处理 `/thumbnail`
- `src-tauri/crates/tt-application/src/services/host_resource_service/user_data.rs` 处理 `/characters/*`、`/User Avatars/*`、`/backgrounds/*`、`/assets/*`、`/user/images/*`、`/user/files/*`

请求处理步骤：

1. 校验请求方法，只接受 `GET` / `HEAD` / `OPTIONS`。
2. 通过 `src-tauri/crates/tt-contracts/src/client_asset_paths.rs` 解析并校验路径，再由 `src-tauri/crates/tt-application/src/services/host_resource_service/route_classifier.rs` 分类到具体资源处理器。
3. 通过 `src-tauri/crates/tt-adapter-media/src/host_resources.rs` 一次完成选源、打开文件和 metadata/revision 构造。
4. 返回真实 bytes、正确 `Content-Type`、`Cache-Control: private, no-cache`、weak ETag 和 Last-Modified；条件命中时按 transport capability 返回 304 或完整 200（见 [HostResourceCaching.md](HostResourceCaching.md)）。
   - 对用户静态资源端点（如 `/backgrounds/*`）若请求携带 `Range`，支持单范围并返回 `206 + Content-Range`（见 [MediaAssetContract.md](MediaAssetContract.md)）。
5. 未命中时返回真正 `404`，不回退到 `index.html`。

### 3.2 开发态本地 Web 入口

- `scripts/tauri-dev-server.mjs` 只在主应用入口注入 `src/dev-sw-bootstrap.js`，标签上带 `devUrl` 的 origin。引导脚本只为这个 origin 的文档安装资源桥：移动端 dev 经 Tauri app 协议代理 dev server，这些资源由宿主 web resource 钩子提供，与打包运行一致。生产入口不注册 SW。
- 引导脚本负责注册 `/tt-ext-sw.js`、提供 window 代理和发布[就绪信号](../FrontendHostContract.md#22-就绪信号publicproject)。新 WebView 会话若继承旧 controller，先注销旧注册并重载，避免复用失效的 Wry 协议过滤器。
- 页面未受控时（首次安装或强制刷新），引导脚本先监听 `controllerchange`，再请 active worker 执行 `clients.claim()`；页面受控后才发布就绪信号。
- Service Worker 将上述同源资源请求转发到 `tt-ext` 自定义 scheme。
- Rust 侧 `register_uri_scheme_protocol("tt-ext", ...)` 在 dev 下统一分发上述资源请求。
- `If-Range`、`If-None-Match`、`If-Modified-Since` 会触发 custom scheme 跨源 preflight，直接通过通用 header wire 进入 IPC；其余 Service Worker `fetch(tt-ext)` 失败时切换到 window-context `fetch(tt-ext)`，正文以 transferable `ArrayBuffer` 返回。
- window 代理在 DOMContentLoaded 后开始接收请求：`<head>` 中没有经它加载的资源，`/css/user.css` 在安全模式提示答复后才动态插入。

## 4. 明确不支持的内容

- 不支持 SillyTavern 的 Node-only backend plugins。
- 不提供通用“前端伪静态服务器”或任意文件读取能力。
