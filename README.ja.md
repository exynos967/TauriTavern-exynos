<div align="center">

<img src="docs/images/lumentavern-logo.svg" alt="LumenTavern" width="420">

# LumenTavern

**Rust（Tauri v2）と SillyTavern フロントエンドエコシステムで構築したネイティブデスクトップ・モバイルアプリ**

[简体中文](README.md) · [English](README.en.md) · **日本語** · [Русский](README.ru.md) · [Português (Brasil)](README.pt-BR.md)

[GitHub Releases](https://github.com/exynos967/LumenTavern/releases) · [Issues](https://github.com/exynos967/LumenTavern/issues)

[![Release](https://img.shields.io/github/v/release/exynos967/LumenTavern?style=flat-square&color=1f9d96)](https://github.com/exynos967/LumenTavern/releases/latest)
[![License](https://img.shields.io/github/license/exynos967/LumenTavern?style=flat-square)](LICENSE)
[![Stars](https://img.shields.io/github/stars/exynos967/LumenTavern?style=flat-square&labelColor=black&color=ffcb47)](https://github.com/exynos967/LumenTavern/stargazers)
[![Issues](https://img.shields.io/github/issues/exynos967/LumenTavern?style=flat-square&logo=github)](https://github.com/exynos967/LumenTavern/issues)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux%20%C2%B7%20Android%20%C2%B7%20iOS-1f9d96?style=flat-square)](https://github.com/exynos967/LumenTavern/releases)

</div>

## ダウンロード

<div align="center">

[![⬇ Download LumenTavern](https://img.shields.io/badge/%E2%AC%87_Download-LumenTavern-1f9d96?style=for-the-badge)](https://github.com/exynos967/LumenTavern/releases)

**[GitHub Releases](https://github.com/exynos967/LumenTavern/releases) から各プラットフォーム向けビルドをダウンロードするか、以下の手順でソースからビルドできます**

[![Windows](https://custom-icon-badges.demolab.com/badge/Windows-0078D6?logo=windows11&logoColor=white&style=flat-square)](https://github.com/exynos967/LumenTavern/releases)
[![macOS](https://img.shields.io/badge/macOS-000000?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![Linux](https://img.shields.io/badge/Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://github.com/exynos967/LumenTavern/releases)
[![Android](https://img.shields.io/badge/Android-3DDC84?style=flat-square&logo=android&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![iOS](https://img.shields.io/badge/iOS-0D96F6?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![HarmonyOS Beta](https://img.shields.io/badge/HarmonyOS-Beta-000000?style=flat-square&logo=harmonyos&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)

</div>

> [!TIP]
> **Windowsポータブル版**：システムに WebView2 ランタイムが必要です。
>
> **HarmonyOS（ベータ）**：Release の HAP は HarmonyOS NEXT 向けです。ご自身の証明書で署名してからインストールしてください。[Auto-Installer](https://github.com/likuai2010/auto-installer/) の利用をおすすめします。現在はエミュレーターでのみテストしています。
>
> **セーフモード復旧**：アプリが起動しない場合は、3 分以内に LumenTavern の終了と再起動を 5 回続けると、セーフモードに入るか確認されます。

## LumenTavern とは

LumenTavern は、**Rust（Tauri v2）** と [SillyTavern](https://github.com/SillyTavern/SillyTavern) フロントエンドエコシステムを基盤としたネイティブデスクトップ・モバイルアプリです。上流の使いやすいフロントエンド体験を保ちながら、Rust 製のネイティブバックエンドによってローカル SQLite ストレージ、インテリジェントな世界情報（World Info）コンパイラ、高速な描画と同期機能を提供します。

Node.js のインストールやコマンドライン操作は不要です。ダウンロードしてそのまま起動でき、キャラクターカード、チャット、プリセット、世界情報、フロントエンド拡張は SillyTavern と高い互換性を維持します。

> 注：LumenTavern は独立して管理されているオープンソースプロジェクトであり、SillyTavern の公式クライアントではありません。AGPL-3.0 ライセンスのもと無償で公開されています。利用前にライセンス条項をご確認ください。

## 主な機能

- 🖥️ **クロスプラットフォーム・ネイティブ**：Windows、macOS、Linux、Android、iOS で一貫した体験を提供。ネイティブの HarmonyOS NEXT 版は現在ベータ対応
- 🗄️ **ローカル SQLite データベースストレージ**：ネイティブ SQLite エンジンでローカルデータを管理し、高速な読み書きとトランザクション整合性を実現
- 🧠 **スマート世界情報コンパイラ**：オフライン IR（中間表現）コンパイル、エントリ依存グラフ解析、ハイブリッド検索パイプラインを内蔵し、大規模な世界情報でも高精度かつ高速に評価
- 🎭 **SillyTavern 互換性と拡張管理**：キャラクターカード、チャット、プリセット、世界情報のデータ形式に対応。ネイティブ Git を内蔵し、画面上からフロントエンド拡張のインストール・更新・ブランチ切り替えが可能（Node.js 専用バックエンドプラグインは非対応）
- 🔄 **内蔵マルチデバイス同期**：暗号化された LAN ペアリング同期やリモート同期に対応し、端末間でシームレスに連携
- 🤖 **Agent フレームワーク**：ツール呼び出し、Skills、サブエージェント、実行タイムラインを備え、継続的に進化中
- ⚡ **仮想スクロールによる長文チャット描画**：段階的な起動処理と仮想スクロール描画により、非常に長いチャット履歴でも軽快に動作
- 📦 **スムーズな移行**：SillyTavern 用エクスポートスクリプトとアプリ内インポートで簡単に移行可能
- 🔒 **セーフモードとデータ主権**：データはすべて端末内にローカル保存。ポータブルモードや連続起動異常時のセーフモード復旧にも対応

## パフォーマンス最適化

デスクトップとモバイルの双方で長文チャットや大規模な世界情報を快適に扱えるよう、ストレージ・描画・起動の各層を最適化しています。

- **SQLite ストレージと差分 I/O**：ローカル SQLite にリポジトリ epoch 読み取りキャッシュ、差分保存、競合ガードを組み合わせ、不要な全量読み書きを削減。状態バージョンがない場合は全件スキャンを `O(1)` でスキップします。
- **高速なコールドスタートとリソース処理**：段階的起動、BPE トークナイザー辞書の遅延ウォームアップ、起動時ディスク処理のバックグラウンド化を実施。キャラクターカードはシングルパスでストリーム復号し、内蔵テンプレートのサニタイズ・ローカライズ結果もキャッシュします。
- **仮想スクロールと差分ストリーミング描画**：長文履歴を仮想リストで描画し、不要な強制レイアウトや再計測を抑制。ストリーミング応答は Markdown ブロックの差分キャッシュ、単一パス DOM サニタイズ、適応型フレーム制御で滑らかに表示します。
- **大規模エディタの引っかかり低減**：世界情報・長文エディタの差分保存と非表示パネルの遅延 DOM 描画により、同期リフローや巨大なディープコピーを抑えます。
- **正規表現キャッシュとバックトラック保護**：バックエンドの正規表現コンパイルキャッシュで反復処理を高速化し、タイムアウト時は時間制限付き QuickJS サンドボックスへ自動フォールバックしてフリーズを防ぎます。

## スマート世界情報コンパイラ（World Info Compiler）

大規模な世界情報で起きがちな「発火漏れ・キーワード管理の負担・無関係な設定によるトークン圧迫」を解決するため、Rust ネイティブの**スマート世界情報コンパイラ**を搭載しています（既存の SillyTavern 世界情報と完全互換で、設定パネルから切り替え・診断可能）。

- **オフライン差分コンパイルと IR 派生テーブル**：世界情報をエントリ／ユニット単位で永続 IR（エンティティ別名・分類・条件付き依存エッジ・階層要約）へ差分コンパイルし、SQLite 派生テーブルへ原子的に保存。編集・削除・マルチデバイス同期後も自動で整合性を保ちます。
- **並列ハイブリッド検索と依存グラフ伝播**：**スコープ付き SQLite FTS 全文検索**、**ユニット単位のバッチベクトル検索**（ローカルおよび独立したリモート Embedding＋クエリ埋め込みキャッシュ対応）、**依存グラフ伝播／有界ローカル閉包（PPR）** を並列実行し、別名や暗喩・関連設定も高精度に呼び出します。
- **AI RP 検索プランナー（サブ API 連携）**：高速なサブ API を組み合わせて直近の会話から検索計画とマルチステップ照会を実行。**動的タイムバジェット・条件付きキャンセルロールバック・待機ステータス表示**により、再現率と応答速度を両立します。
- **階層詳細（LoD）とトークン予算制御**：関連度とトークン予算に応じて要約ブリーフと原文を動的に使い分け、極性・排他エッジや常駐コア設定の可視性、アクティブ規則の指示を整理してコンテキスト消費を抑えます。

## アーキテクチャ概要

Rust バックエンドは、Clean Architecture に基づく Cargo ワークスペース（`src-tauri/crates/`）として構成されています。

- **Rust ホストアプリとコンポジションルート**：Tauri ホスト、コマンドディスパッチ層、依存組み立てのコンポジションルート
- `tt-application` · `tt-ports` · `tt-domain` · `tt-contracts`：ユースケース、ポート、ドメインモデル、crate 間の契約
- `tt-adapter-*`：SQLite ストレージ、スマート世界情報コンパイラ・ハイブリッド検索、HTTP、メディア、同期、拡張、トークナイザーなどの実装

フロントエンドは SillyTavern フロントエンドエコシステムにモジュール化された Tauri 注入レイヤー（`src/tauri/main/`）を組み合わせ、フロントエンドのホストプラットフォーム ABI ブリッジ層を通じて Rust バックエンドと通信します。詳しくは [docs/BackendStructure.md](docs/BackendStructure.md) と [docs/FrontendGuide.md](docs/FrontendGuide.md) をご覧ください。

<details>
<summary><b>🛠 ソースからのビルドと開発</b>（前提環境 · 主なコマンド · Tauri Pilot · ポータブルビルド · FasTools）</summary>

**前提環境**：Rust stable（edition 2024）· Node.js 22.13 以降 · pnpm 11 · Tauri CLI

```bash
git clone https://github.com/exynos967/LumenTavern.git
cd LumenTavern
pnpm install
```

**主なコマンド**：

```bash
pnpm run check         # フロントエンドのガードレール、型、契約と Rust 開発チェック
pnpm run web:build     # フロントエンドバンドルをビルド（Rspack）
pnpm run tauri:dev     # デスクトップ開発モード
pnpm run tauri:build   # デスクトップ用インストーラーをビルド
pnpm run android:dev   # Android 開発モード
pnpm run ios:dev       # iOS 開発モード
```

**Tauri Pilot（AI エージェントを使った UI 開発）**

このプロジェクトには、開発時にのみ有効になる [Tauri Pilot](https://github.com/mpiton/tauri-pilot) プラグインと権限設定が含まれています。アクセシビリティのスナップショットを通じて、AI エージェントがデスクトップ、Android、iOS シミュレーターの WebView を確認・操作できます。通常の開発コマンドとリリースビルドでは有効になりません。

```bash
cargo install tauri-pilot-cli  # 初回のみ必要
pnpm run tauri:dev:pilot       # デスクトップ
pnpm run android:dev:pilot     # Android。接続前にソケットを転送（docs/AndroidDevelopment.md）
pnpm run ios:dev:pilot         # iOS シミュレーター
```

アプリを起動したら、別のターミナルで次の基本手順を実行します。

```bash
tauri-pilot ping
tauri-pilot snapshot -i
tauri-pilot click @e3          # 現在のスナップショットにある ref を使用
tauri-pilot diff -i
tauri-pilot logs --level error
```

操作前にスナップショットを取得し、一度に 1 つずつ操作してください。非同期の更新後は `wait` を使い、確認には `assert` を優先します。MCP に対応したエージェントでは、`tauri-pilot mcp` を stdio サーバーとして登録できます。

**ポータブルビルド**：`pnpm run tauri:build:portable`（`release/` へ出力）。実行ファイルと同じディレクトリに `portable.flag` を配置するとポータブルモードで動作します。

**FasTools**：開発と配布時の問題調査に推奨しているツールセットです。`pnpm run fastools:build` でビルドし、`pnpm run fastools:run` で実行します。

各プラットフォームについては、[docs/AndroidDevelopment.md](docs/AndroidDevelopment.md) と [docs/iOSDevelopment.md](docs/iOSDevelopment.md) をご覧ください。

</details>

## ドキュメント

- [docs/FrontendGuide.md](docs/FrontendGuide.md)：フロントエンドのアーキテクチャと拡張ガイド
- [docs/FrontendHostContract.md](docs/FrontendHostContract.md)：公開ホストレイヤーの契約
- [docs/BackendStructure.md](docs/BackendStructure.md)：バックエンドの Clean Architecture と crate 境界
- [docs/CurrentState/](docs/CurrentState/README.md)：実装済みモジュールの現状

## コントリビューション

Issue と Pull Request を受け付けています。最初に [CONTRIBUTING.md](CONTRIBUTING.md) を読み、緊急の修正を除いて `dev` ブランチを対象にしてください。

## 謝辞とライセンス

基盤となる成果を築いたオープンソースプロジェクト [TauriTavern](https://github.com/Darkatse/TauriTavern) に心より感謝いたします。あわせて、[SillyTavern](https://github.com/SillyTavern/SillyTavern)、[Tauri](https://tauri.app/) およびエコシステムプロジェクト（[Cocktail](https://github.com/Lianues/cocktail)、[Tavern-Helper](https://github.com/N0VI028/JS-Slash-Runner)、[LittleWhiteBox](https://github.com/RT15548/LittleWhiteBox)、[MikTik](https://github.com/Darkatse/MikTik)）、さらに HarmonyOS 版の移植を手がけた [@LeenHawk](https://github.com/LeenHawk) さんに感謝します。

[AGPL-3.0](LICENSE)（SillyTavern と同系統のライセンス）のもとで公開しています。

[![Contributors](https://contrib.rocks/image?repo=exynos967/LumenTavern)](https://github.com/exynos967/LumenTavern/graphs/contributors)

<p align="center"><sub><em>心を込めて開発しています ❤️ — LumenTavern</em></sub></p>
