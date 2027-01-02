<div align="center">

<img src="docs/images/lumentavern-logo.svg" alt="LumenTavern" width="420">

# LumenTavern

**Aplicativo nativo para computadores e dispositivos móveis construído com Rust (Tauri v2) e o ecossistema frontend do SillyTavern**

[简体中文](README.md) · [English](README.en.md) · [日本語](README.ja.md) · [Русский](README.ru.md) · **Português (Brasil)**

[GitHub Releases](https://github.com/exynos967/LumenTavern/releases) · [Issues](https://github.com/exynos967/LumenTavern/issues)

[![Release](https://img.shields.io/github/v/release/exynos967/LumenTavern?style=flat-square&color=1f9d96)](https://github.com/exynos967/LumenTavern/releases/latest)
[![License](https://img.shields.io/github/license/exynos967/LumenTavern?style=flat-square)](LICENSE)
[![Stars](https://img.shields.io/github/stars/exynos967/LumenTavern?style=flat-square&labelColor=black&color=ffcb47)](https://github.com/exynos967/LumenTavern/stargazers)
[![Issues](https://img.shields.io/github/issues/exynos967/LumenTavern?style=flat-square&logo=github)](https://github.com/exynos967/LumenTavern/issues)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux%20%C2%B7%20Android%20%C2%B7%20iOS-1f9d96?style=flat-square)](https://github.com/exynos967/LumenTavern/releases)

</div>

## Baixar

<div align="center">

[![⬇ Download LumenTavern](https://img.shields.io/badge/%E2%AC%87_Download-LumenTavern-1f9d96?style=for-the-badge)](https://github.com/exynos967/LumenTavern/releases)

**Baixe os pacotes pré-compilados no [GitHub Releases](https://github.com/exynos967/LumenTavern/releases) ou compile a partir do código-fonte seguindo o guia abaixo**

[![Windows](https://custom-icon-badges.demolab.com/badge/Windows-0078D6?logo=windows11&logoColor=white&style=flat-square)](https://github.com/exynos967/LumenTavern/releases)
[![macOS](https://img.shields.io/badge/macOS-000000?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![Linux](https://img.shields.io/badge/Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://github.com/exynos967/LumenTavern/releases)
[![Android](https://img.shields.io/badge/Android-3DDC84?style=flat-square&logo=android&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![iOS](https://img.shields.io/badge/iOS-0D96F6?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![HarmonyOS Beta](https://img.shields.io/badge/HarmonyOS-Beta-000000?style=flat-square&logo=harmonyos&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)

</div>

> [!TIP]
> **Versão portátil para Windows**: requer o WebView2 Runtime instalado no sistema.
>
> **HarmonyOS (beta)**: o HAP das releases é para o HarmonyOS NEXT. Assine com seu próprio certificado para instalar; recomendamos o [Auto-Installer](https://github.com/likuai2010/auto-installer/). Até agora, foi testado apenas no emulador.
>
> **Recuperação via modo seguro**: se o aplicativo não abrir, feche e abra o LumenTavern 5 vezes seguidas em até 3 minutos; ele vai perguntar se você quer entrar no modo seguro.

## O que é o LumenTavern

O LumenTavern é um aplicativo nativo para desktop e dispositivos móveis construído com **Rust (Tauri v2)** e o ecossistema frontend do [SillyTavern](https://github.com/SillyTavern/SillyTavern). Ele preserva a experiência familiar do frontend enquanto substitui o runtime por um backend nativo em Rust com armazenamento local em SQLite, compilador inteligente de Informações do Mundo e recursos modernos de engenharia.

Não é preciso instalar o Node.js nem usar a linha de comando: basta baixar e executar. Seus cartões de personagem, chats, predefinições, Informações do Mundo e extensões de frontend continuam compatíveis com o SillyTavern.

> Observação: o LumenTavern é um projeto independente de código aberto, não um cliente oficial do SillyTavern. Ele é gratuito e distribuído sob a licença AGPL-3.0. Consulte os termos da licença antes de usar.

## Principais recursos

- 🖥️ **Nativo em múltiplas plataformas**: Windows, macOS, Linux, Android e iOS com a mesma experiência de uso; o suporte nativo ao HarmonyOS NEXT está em beta
- 🗄️ **Armazenamento local em banco de dados SQLite**: motor SQLite nativo para dados locais estruturados, garantindo leitura e escrita rápidas, consistência transacional e persistência confiável
- 🧠 **Compilador inteligente de Informações do Mundo (World Info)**: compilação offline em IR (representação intermediária), análise de grafo de dependências entre entradas e busca híbrida para maior precisão e velocidade em lorebooks extensos
- 🎭 **Compatibilidade com o SillyTavern e extensões**: compatível com cartões de personagem, chats, predefinições e Informações do Mundo; o Git nativo integrado permite instalar, atualizar e trocar de branch das extensões de frontend pela própria interface (plugins de backend exclusivos para Node.js não são compatíveis)
- 🔄 **Sincronização integrada entre dispositivos**: pareamento criptografado pela rede local e sincronização remota automática entre dispositivos
- 🤖 **Agent Framework**: chamadas de ferramentas, Skills, subagentes e linha do tempo de execução; em evolução contínua
- ⚡ **Renderização com rolagem virtual para chats longos**: inicialização em etapas combinada à rolagem virtual mantém a fluidez mesmo em conversas muito longas
- 📦 **Migração facilitada**: scripts de exportação do SillyTavern e importação direta dentro do aplicativo
- 🔒 **Modo seguro e autonomia de dados**: tudo fica salvo localmente no seu dispositivo, com modo portátil e recuperação automática em modo seguro após falhas consecutivas de inicialização

## Engenharia de Desempenho

O LumenTavern foi otimizado de ponta a ponta para conversas muito longas, lorebooks extensos e interações fluidas no desktop e no mobile:

- **SQLite e leitura/escrita incremental**: SQLite local transacional com cache somente leitura por época de repositório, salvamento incremental e proteção contra conflitos evita regravações completas desnecessárias, pulando varreduras completas de variáveis em `O(1)` quando não há versões de estado.
- **Inicialização rápida e carregamento eficiente**: boot em etapas, aquecimento sob demanda do tokenizador BPE e manutenção de disco em segundo plano aceleram a abertura; cartões de personagem usam decodificação em passagem única e os resultados de sanitização/localização de templates nativos ficam em cache.
- **Rolagem virtual e renderização incremental em streaming**: a lista virtualizada evita reflows forçados e medições repetidas de altura em chats longos; respostas em streaming combinam cache incremental de blocos Markdown, sanitização DOM em passagem única e agendamento adaptativo de quadros.
- **Editores grandes sem engasgos**: persistência incremental de Informações do Mundo e renderização DOM adiada para painéis ocultos reduzem refluxos síncronos e cópias profundas redundantes.
- **Cache de regex com proteção contra travamentos**: o backend armazena regex compiladas em cache e, em caso de timeout por backtracking excessivo, recorre automaticamente a uma sandbox QuickJS com limite de tempo.

## Compilador Inteligente de Informações do Mundo (World Info Compiler)

Para superar os limites do acionamento tradicional apenas por palavras-chave — falhas de ativação, manutenção trabalhosa de sinônimos e desperdício de tokens — o LumenTavern traz um **Compilador Inteligente de World Info** nativo em Rust (100% compatível com o formato do SillyTavern, com alternância de modo e diagnóstico no painel):

- **Compilação incremental offline e tabelas IR derivadas**: compila lorebooks por entrada/unidade em IR persistente (apelidos de entidades, categorias, arestas condicionais de dependência e resumos em camadas), gravado atomicamente em tabelas derivadas no SQLite com controle de concorrência e consistência automática após edições, exclusões ou sincronização.
- **Busca híbrida paralela e propagação em grafo**: executa em paralelo **busca textual SQLite FTS com escopo**, **busca vetorial em lote por unidade** (com suporte a embeddings locais ou endpoint remoto dedicado com cache de consulta) e **propagação no grafo de dependências / fecho local limitado (PPR)** — recuperando contexto relevante mesmo com apelidos ou referências indiretas.
- **Planejador de busca AI RP (API auxiliar)**: permite usar uma API auxiliar rápida para planejar consultas em múltiplas etapas a partir do diálogo recente, com **orçamento dinâmico de tempo, rollback condicional de cancelamento e indicador visual de busca** para equilibrar precisão e latência.
- **Níveis de Detalhe (LoD) e controle de orçamento de tokens**: equilibra dinamicamente resumos objetivos e texto completo dentro do limite de tokens, tratando arestas de polaridade/exclusão, visibilidade de entradas constantes e diretrizes de regras ativas.

## Visão geral da arquitetura

O backend em Rust é organizado como um workspace Cargo (`src-tauri/crates/`) baseado em Clean Architecture:

- **Aplicação host em Rust e raiz de composição**: host Tauri, camada de despacho de comandos e raiz de composição de dependências
- `tt-application` · `tt-ports` · `tt-domain` · `tt-contracts`: casos de uso, portas, modelos de domínio e contratos entre crates
- `tt-adapter-*`: adaptadores concretos para armazenamento SQLite, compilação inteligente e busca híbrida de Informações do Mundo, HTTP, mídia, sincronização, extensões e tokenização

O frontend combina o ecossistema SillyTavern com uma camada modular de integração com o Tauri (`src/tauri/main/`), comunicando-se com o backend em Rust por meio da camada ponte de ABI da plataforma host no frontend. Consulte [docs/BackendStructure.md](docs/BackendStructure.md) e [docs/FrontendGuide.md](docs/FrontendGuide.md) para saber mais.

<details>
<summary><b>🛠 Compilação a partir do código-fonte e desenvolvimento</b> (pré-requisitos · comandos comuns · Tauri Pilot · builds portáteis · FasTools)</summary>

**Pré-requisitos**: Rust stable (edition 2024) · Node.js 22.13+ · pnpm 11 · Tauri CLI

```bash
git clone https://github.com/exynos967/LumenTavern.git
cd LumenTavern
pnpm install
```

**Comandos comuns**:

```bash
pnpm run check         # verificações de frontend, tipos, contratos e código Rust
pnpm run web:build     # gera os bundles do frontend com Rspack
pnpm run tauri:dev     # modo de desenvolvimento para desktop
pnpm run tauri:build   # compila os instaladores para desktop
pnpm run android:dev   # modo de desenvolvimento para Android
pnpm run ios:dev       # modo de desenvolvimento para iOS
```

**Tauri Pilot (desenvolvimento de frontend com agentes de IA)**

O projeto inclui o plugin [Tauri Pilot](https://github.com/mpiton/tauri-pilot) e suas permissões somente para desenvolvimento. Com ele, um agente de IA pode inspecionar e operar o WebView no desktop, no Android e no Simulador do iOS por meio de snapshots de acessibilidade. Os comandos normais de desenvolvimento e as compilações de lançamento não ativam esse recurso.

```bash
cargo install tauri-pilot-cli  # necessário apenas uma vez
pnpm run tauri:dev:pilot       # desktop
pnpm run android:dev:pilot     # Android; encaminhe o socket antes, veja docs/AndroidDevelopment.md
pnpm run ios:dev:pilot         # Simulador do iOS
```

Depois de iniciar o aplicativo, use outro terminal para executar o fluxo básico:

```bash
tauri-pilot ping
tauri-pilot snapshot -i
tauri-pilot click @e3          # use um ref do snapshot atual
tauri-pilot diff -i
tauri-pilot logs --level error
```

Tire um snapshot antes de interagir e execute uma ação por vez. Use `wait` após atualizações assíncronas e prefira `assert` para verificar o resultado. Um agente compatível com MCP pode registrar `tauri-pilot mcp` como servidor stdio.

**Builds portáteis**: execute `pnpm run tauri:build:portable` (gera os arquivos em `release/`). Para ativar o modo portátil, coloque um arquivo `portable.flag` junto ao executável.

**FasTools**: conjunto recomendado de ferramentas para desenvolvimento e diagnóstico de distribuição. Compile com `pnpm run fastools:build` e execute com `pnpm run fastools:run`.

Os detalhes de cada plataforma estão em [docs/AndroidDevelopment.md](docs/AndroidDevelopment.md) e [docs/iOSDevelopment.md](docs/iOSDevelopment.md).

</details>

## Documentação

- [docs/FrontendGuide.md](docs/FrontendGuide.md): arquitetura do frontend e guia de extensões
- [docs/FrontendHostContract.md](docs/FrontendHostContract.md): contrato público da camada de host
- [docs/BackendStructure.md](docs/BackendStructure.md): Clean Architecture do backend e limites entre crates
- [docs/CurrentState/](docs/CurrentState/README.md): estado atual dos módulos implementados

## Como contribuir

Issues e Pull Requests são bem-vindos. Leia primeiro o [CONTRIBUTING.md](CONTRIBUTING.md) e, exceto em correções urgentes, use a branch `dev` como destino.

## Agradecimentos e licença

Agradecimento especial ao projeto de código aberto [TauriTavern](https://github.com/Darkatse/TauriTavern) por seu trabalho fundamental, bem como ao [SillyTavern](https://github.com/SillyTavern/SillyTavern), ao [Tauri](https://tauri.app/) e aos projetos do ecossistema — [Cocktail](https://github.com/Lianues/cocktail), [Tavern-Helper](https://github.com/N0VI028/JS-Slash-Runner), [LittleWhiteBox](https://github.com/RT15548/LittleWhiteBox), [MikTik](https://github.com/Darkatse/MikTik) e a [@LeenHawk](https://github.com/LeenHawk) pelo porte para o HarmonyOS.

Distribuído sob a licença [AGPL-3.0](LICENSE), da mesma família de licenças usada pelo SillyTavern.

[![Contributors](https://contrib.rocks/image?repo=exynos967/LumenTavern)](https://github.com/exynos967/LumenTavern/graphs/contributors)

<p align="center"><sub><em>Feito com carinho e cuidado ❤️ — LumenTavern</em></sub></p>
