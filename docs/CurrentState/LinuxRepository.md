# Linux 分发现状

本文记录 LumenTavern 当前的 Linux 分发方式、打包配置和维护边界。LumenTavern 当前以 GitHub Releases（`exynos967/LumenTavern`）、Nix flake 与本地 Flatpak 源码构建为主要分发途径；如部署自建 Linux 系统软件源，默认使用 `stable`，Canary 走独立路径，不混入 Stable 索引。

## 支持范围

| 系统 | 入口 | 版本与架构 |
| --- | --- | --- |
| Debian | DEB / APT | 12+，`amd64` / `arm64` |
| Ubuntu | DEB / APT | 22.04 LTS+，`amd64` / `arm64` |
| Fedora | RPM / DNF | Fedora 当前支持版本，`x86_64` / `aarch64` |
| openSUSE Leap | RPM / Zypper | 16.0，`x86_64` / `aarch64` |
| Nix / NixOS | flake | `x86_64-linux` / `aarch64-linux` |
| Flatpak | 源码构建 / 独立软件源 | `x86_64`；`aarch64` 待验证 |

DEB/RPM 构建要求 `GLIBC_2.34`，并依赖 WebKitGTK 4.1、GTK 3、GStreamer 与 D-Bus 1 runtime；构建环境同时需要 D-Bus development metadata。RPM payload 使用 zstd 压缩，安装端需要 rpm 4.14 以上。openSUSE Leap 15.x 不能可靠验证当前的 Ed25519 RPM 签名，因此不在支持范围内。

## 分发渠道与信任边界

- **GitHub Releases**：`exynos967/LumenTavern` 的 Stable 与 Canary Release 直接发布 DEB、RPM、AppImage 与便携版二进制产物，供各发行版下载安装。
- **自建软件源与签名（可选）**：仓库保留 APT/DNF/Zypper、Flatpak 软件源与 Nix binary cache 的打包和发布脚本，由发布方按自身域名与密钥基础设施启用；LumenTavern 不复用上游独立域名或上游签名密钥。OpenPGP 与 Nix cache key 应保持两套独立的信任机制，不复用私钥。
- **安装脚本**：仓库中的 `scripts/install-linux.sh` 使用 POSIX `sh` 语法，支持 sh、Dash、Bash 与 Zsh，支持 `--channel stable|canary`、`--method nix` 与 `--dry-run`。启用自建软件源时需将其仓库地址与公钥指向对应自建源。

## DEB / RPM 打包

Debian、Ubuntu、Fedora 与 openSUSE 的安装包由 Tauri 打包链路生成并随 GitHub Releases 分发。若配置自建 APT/DNF/Zypper 软件源：

- APT 使用独立的 keyring 文件与 `.sources` 配置，按 `stable` / `canary` 套件隔离，并通过 `InRelease` / `Release.gpg` 校验签名；
- DNF 与 Zypper 使用独立 GPG 公钥与 repo 配置，分别指向 `fedora` / `opensuse/16.0` 下的 `stable` 或 `canary` 路径，并同时校验软件包与 `repomd.xml` 签名。

## Nix / NixOS

项目根目录的 `flake.nix` 提供 packages、apps 与 checks，并由 `flake.lock` 固定 Nixpkgs。直接运行或构建：

```bash
nix run github:exynos967/LumenTavern
nix build github:exynos967/LumenTavern
```

Rust 依赖直接由 `src-tauri/Cargo.lock` 中的版本和 checksum 固定，不额外维护容易与 lockfile 漂移的整体 `cargoHash`。如果以后加入 Git 来源的 crate，需要在 `cargoLock.outputHashes` 中显式固定相应源码。
`pnpmDeps` 仍是一个整体的离线依赖仓库；`pnpm-lock.yaml` 变化后，需要按 Nix 构建报告的实际值手动更新其固定哈希。

当前固定输入应使用包含 flake 的提交 SHA；后续 release tag 包含 flake 后，也可固定到 tag：

```bash
nix run github:exynos967/LumenTavern/<commit-sha>
nix run github:exynos967/LumenTavern/<release-tag>
```

如部署自建 Nix binary cache，multi-user Nix 需由管理员在 `/etc/nix/nix.conf` 配置对应的 `extra-substituters` 与 `extra-trusted-public-keys`；若 Nix 报告 `ignoring untrusted substituter`，缓存不会生效并回退到本地构建。

当前验证状态：

- `x86_64-linux` 已完成离线依赖恢复、release 构建、动态库检查和隔离启动。
- `aarch64-linux` flake output 已通过求值，仍需原生 ARM64 runner 完成构建与启动验证。
- 非 NixOS 宿主可能需要 NixGL 或 `nix-system-graphics` 连接宿主 GPU 驱动。

## Flatpak

`packaging/flatpak/` 提供基于 GNOME 50 SDK 的源码构建 manifest（App ID 保持 `com.tauritavern.client`）。pnpm 与 Cargo
依赖由 lockfile 生成固定清单，构建阶段不访问网络；Tauri 的 DEB staging tree
只用于复用资源安装布局，不复用 Ubuntu 构建的二进制。

本地构建：

```bash
pnpm run flatpak:build
```

当前 `x86_64` 已完成离线构建、AppStream/desktop 校验、动态库检查、Flatpak
bundle 导出、临时安装与隔离启动。manifest 使用 portal-first 权限，不开放整个
Home 目录；在桌面导出统一接入保存门户前，暂时直接开放 XDG Downloads 目录读写。
目录选择持久授权、导入导出、拖放、通知、媒体和 LAN Sync 仍需在真实桌面会话中
逐项验收；`aarch64` 尚未作为正式发布架构。

## 发布与缓存

正式版由 `.github/workflows/stable-release.yml` 在 Release 发布后构建。CI
保留人工编写的 Release notes，只追加各平台产物；若配置了自建仓库凭据，APT/RPM、Flatpak 与 Nix
cache 在 Release 资产上传成功后作为非阻塞后置任务更新。

Canary 也在 GitHub Release 成功更新后发布 Linux 产物：

- APT suite：`canary`
- Fedora：`rpm/fedora/canary/$basearch`
- openSUSE：`rpm/opensuse/16.0/canary/$basearch`
- Nix：`nix run github:exynos967/LumenTavern/Canary#canary`

Canary CI 自动读取 GitHub 最新正式 Release 作为版本基线。以 2.1.1 为例，APT 使用 `2.1.1+canary.<run>.g<sha>`，RPM 使用 `2.1.1-2.canary.<run>.g<sha>`；它们高于当前正式包，同时低于任何后续正式版本。Canary 与 Stable 如共用自建 Nix binary cache，Nix store path 按内容寻址，不会发生渠道覆盖。

## 维护边界

1. APT 通过 `InRelease` / `Release.gpg` 建立信任；RPM 同时签署软件包和 `repomd.xml`。
2. 私钥不进入 Git、对象存储、构建产物或日志。日常 OpenPGP 发布环境只持有签名子密钥。
3. 版本化负载和普通索引先上传，各仓库的签名指针最后更新；公钥独立维护，清单在发布完成后更新。
4. 可变入口使用 `Cache-Control: no-cache`；版本化软件包和哈希对象使用 `public, max-age=31536000, immutable`。
5. Nix cache 只接收从确定 Git revision 构建并由专用 Nix key 签名的 runtime closure、Cargo lockfile 依赖闭包和 pnpm dependency paths。
6. Stable tag 发布后不移动。Canary Nix 使用显式 `canary` 输出和提交身份，不替代默认 Stable 包。
7. 启用自建软件源时，每次发布后从公开域名验证签名、索引和实际软件下载，不只验证私有存储端点。
8. OpenPGP 签名子密钥应定期在过期前完成轮换。
9. pnpm 或 Cargo lockfile 变化时同步更新并校验 Flatpak 离线依赖清单。
10. Flatpak 的哈希对象和静态增量长期缓存；summary、refs、描述文件和发布清单
    使用 `no-cache`，并在对象上传完成后更新。
