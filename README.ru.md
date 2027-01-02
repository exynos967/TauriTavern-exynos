<div align="center">

<img src="docs/images/lumentavern-logo.svg" alt="LumenTavern" width="420">

# LumenTavern

**Нативное приложение для компьютеров и мобильных устройств на Rust (Tauri v2) и экосистеме фронтенда SillyTavern**

[简体中文](README.md) · [English](README.en.md) · [日本語](README.ja.md) · **Русский** · [Português (Brasil)](README.pt-BR.md)

[GitHub Releases](https://github.com/exynos967/LumenTavern/releases) · [Issues](https://github.com/exynos967/LumenTavern/issues)

[![Release](https://img.shields.io/github/v/release/exynos967/LumenTavern?style=flat-square&color=1f9d96)](https://github.com/exynos967/LumenTavern/releases/latest)
[![License](https://img.shields.io/github/license/exynos967/LumenTavern?style=flat-square)](LICENSE)
[![Stars](https://img.shields.io/github/stars/exynos967/LumenTavern?style=flat-square&labelColor=black&color=ffcb47)](https://github.com/exynos967/LumenTavern/stargazers)
[![Issues](https://img.shields.io/github/issues/exynos967/LumenTavern?style=flat-square&logo=github)](https://github.com/exynos967/LumenTavern/issues)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux%20%C2%B7%20Android%20%C2%B7%20iOS-1f9d96?style=flat-square)](https://github.com/exynos967/LumenTavern/releases)

</div>

## Скачать

<div align="center">

[![⬇ Download LumenTavern](https://img.shields.io/badge/%E2%AC%87_Download-LumenTavern-1f9d96?style=for-the-badge)](https://github.com/exynos967/LumenTavern/releases)

**Скачайте готовые сборки в [GitHub Releases](https://github.com/exynos967/LumenTavern/releases) или соберите приложение из исходного кода по инструкции ниже**

[![Windows](https://custom-icon-badges.demolab.com/badge/Windows-0078D6?logo=windows11&logoColor=white&style=flat-square)](https://github.com/exynos967/LumenTavern/releases)
[![macOS](https://img.shields.io/badge/macOS-000000?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![Linux](https://img.shields.io/badge/Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://github.com/exynos967/LumenTavern/releases)
[![Android](https://img.shields.io/badge/Android-3DDC84?style=flat-square&logo=android&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![iOS](https://img.shields.io/badge/iOS-0D96F6?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![HarmonyOS Beta](https://img.shields.io/badge/HarmonyOS-Beta-000000?style=flat-square&logo=harmonyos&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)

</div>

> [!TIP]
> **Портативная версия для Windows**: в системе должен быть установлен WebView2 Runtime.
>
> **HarmonyOS (бета)**: HAP в релизах предназначен для HarmonyOS NEXT. Перед установкой подпишите его своим сертификатом; рекомендуем [Auto-Installer](https://github.com/likuai2010/auto-installer/). Пока он тестировался только на эмуляторе.
>
> **Восстановление через безопасный режим**: если приложение не открывается, закройте и снова откройте LumenTavern 5 раз подряд в течение 3 минут — приложение спросит, включить ли безопасный режим.

## Что такое LumenTavern

LumenTavern — это нативное настольное и мобильное приложение на базе **Rust (Tauri v2)** и экосистемы фронтенда [SillyTavern](https://github.com/SillyTavern/SillyTavern). Оно сохраняет привычный интерфейс SillyTavern и заменяет серверную часть высокопроизводительным бэкендом на Rust с локальной базой данных SQLite, интеллектуальным компилятором книг мира и современными инженерными возможностями.

Устанавливать Node.js и работать с командной строкой не нужно: достаточно скачать и запустить приложение. Карточки персонажей, чаты, пресеты, информация о мире и расширения фронтенда остаются совместимыми с SillyTavern.

> Примечание: LumenTavern — независимо поддерживаемый проект с открытым исходным кодом, а не официальный клиент SillyTavern. Он распространяется бесплатно по лицензии AGPL-3.0. Перед использованием ознакомьтесь с условиями лицензии.

## Основные возможности

- 🖥️ **Нативная работа на всех платформах**: Windows, macOS, Linux, Android и iOS с единым интерфейсом; нативная поддержка HarmonyOS NEXT в бета-версии
- 🗄️ **Локальное хранилище SQLite**: встроенный движок SQLite обеспечивает высокую скорость чтения и записи, транзакционную целостность и надёжное хранение данных
- 🧠 **Умный компилятор книг мира (World Info)**: офлайн-компиляция в IR (промежуточное представление), анализ графа зависимостей записей и гибридный поиск для высокой точности и скорости срабатывания
- 🎭 **Совместимость с экосистемой SillyTavern**: поддержка карточек персонажей, чатов, пресетов и книг мира; встроенный нативный Git позволяет устанавливать, обновлять и переключать ветки расширений прямо в интерфейсе (плагины бэкенда только для Node.js не поддерживаются)
- 🔄 **Встроенная синхронизация между устройствами**: зашифрованное сопряжение по локальной сети и автоматическая удалённая синхронизация
- 🤖 **Agent Framework**: вызов инструментов, Skills, субагенты и временная шкала выполнения; активно развивается
- ⚡ **Виртуальная прокрутка длинных чатов**: поэтапный запуск и виртуализация длинных переписок сохраняют плавность даже при огромной истории сообщений
- 📦 **Удобный перенос данных**: скрипты экспорта из SillyTavern и импорт прямо в приложении
- 🔒 **Безопасный режим и полный контроль над данными**: всё хранится локально на устройстве, доступны портативный режим и автоматическое восстановление через безопасный режим

## Оптимизация производительности

LumenTavern спроектирован для быстрой и плавной работы с длинными переписками и объёмными книгами мира на компьютерах и мобильных устройствах:

- **SQLite и инкрементальный ввод-вывод**: локальный движок SQLite с кэшированием только для чтения по эпохам репозитория, инкрементальным сохранением и защитой от конфликтов исключает лишние полные перезаписи; при отсутствии версий состояния полное сканирование переменных пропускается за `O(1)`.
- **Быстрый холодный запуск и потоковая загрузка**: поэтапная инициализация, отложенный прогрев словаря BPE-токенизатора и фоновое обслуживание диска ускоряют старт; карточки персонажей декодируются за один проход, а санитизация и локализация встроенных шаблонов кэшируются.
- **Виртуальная прокрутка и инкрементальный рендер потока**: виртуализация длинных чатов устраняет лишние принудительные перерасчёты макета и повторные замеры; потоковый вывод использует инкрементальный кэш Markdown-блоков, однопроходную санитизацию DOM и адаптивное планирование кадров.
- **Плавная работа с большими редакторами**: инкрементальное сохранение книг мира и отложенный DOM-рендер скрытых панелей снижают синхронные перерисовки и глубокое копирование крупных структур.
- **Кэш регулярных выражений и защита от зависаний**: бэкенд кэширует скомпилированные регулярные выражения, а при таймауте катастрофического отката автоматически переключается на ограниченную по времени песочницу QuickJS.

## Умный компилятор книг мира (World Info Compiler)

Чтобы решить типичные проблемы больших книг мира — пропуски срабатываний, ручную поддержку синонимов и перерасход токенов — в LumenTavern встроен нативный Rust-компилятор **World Info Compiler** (полностью совместимый с форматом SillyTavern, с переключением режима и диагностикой прямо в интерфейсе):

- **Офлайн-инкрементальная компиляция и производные IR-таблицы**: книги мира компилируются по записям/единицам в постоянное промежуточное представление (псевдонимы сущностей, категории, условные рёбра зависимостей и многоуровневые сводки) с атомарной записью в производные таблицы SQLite и автоматической синхронизацией после правок, удалений и синка между устройствами.
- **Параллельный гибридный поиск и распространение по графу**: объединяет **полнотекстовый поиск SQLite FTS**, **пакетный векторный поиск на уровне единиц** (локальные и отдельные удалённые Embedding-эндпоинты с кэшем эмбеддингов запросов) и **распространение по графу зависимостей / ограниченное локальное замыкание (PPR)** — точно находя нужный лор даже по псевдонимам и косвенным упоминаниям.
- **Планировщик поиска AI RP (вспомогательный API)**: поддерживает отдельный быстрый вспомогательный LLM-API для анализа контекста и многошагового поиска с **динамическим бюджетом времени, условным откатом при отмене и индикатором состояния** для баланса полноты и задержки.
- **Уровни детализации (LoD) и контроль бюджета токенов**: динамически сочетает краткие сводки и полные тексты в рамках бюджета токенов, учитывая полярность/исключающие связи, видимость постоянных записей и инструкции активных правил.

## Кратко об архитектуре

Бэкенд на Rust организован как рабочее пространство Cargo (`src-tauri/crates/`) по принципам Clean Architecture:

- **Rust-хост и корень композиции**: оболочка Tauri, слой диспетчеризации команд и корень композиции зависимостей
- `tt-application` · `tt-ports` · `tt-domain` · `tt-contracts`: сценарии использования, порты, доменные модели и контракты между crate
- `tt-adapter-*`: реализации хранилища SQLite, компилятора книг мира и гибридного поиска, HTTP, мультимедиа, синхронизации, расширений и токенизации

Фронтенд объединяет экосистему SillyTavern и модульный слой интеграции с Tauri (`src/tauri/main/`), взаимодействуя с бэкендом на Rust через платформенный ABI-мост хоста фронтенда. Подробнее см. в [docs/BackendStructure.md](docs/BackendStructure.md) и [docs/FrontendGuide.md](docs/FrontendGuide.md).

<details>
<summary><b>🛠 Сборка из исходного кода и разработка</b> (требования · основные команды · Tauri Pilot · портативные сборки · FasTools)</summary>

**Требования**: Rust stable (edition 2024) · Node.js 22.13+ · pnpm 11 · Tauri CLI

```bash
git clone https://github.com/exynos967/LumenTavern.git
cd LumenTavern
pnpm install
```

**Основные команды**:

```bash
pnpm run check         # проверки фронтенда, типов, контрактов и Rust-кода
pnpm run web:build     # сборка фронтенда с помощью Rspack
pnpm run tauri:dev     # режим разработки для компьютера
pnpm run tauri:build   # сборка установщиков для компьютера
pnpm run android:dev   # режим разработки Android
pnpm run ios:dev       # режим разработки iOS
```

**Tauri Pilot (разработка интерфейса с помощью ИИ-агентов)**

В проект входит плагин [Tauri Pilot](https://github.com/mpiton/tauri-pilot) с разрешениями, доступными только при разработке. Он позволяет ИИ-агенту проверять и управлять содержимым WebView на компьютере, в Android и в симуляторе iOS через снимки доступности. Обычные команды разработки и сборки релизов его не включают.

```bash
cargo install tauri-pilot-cli  # требуется только один раз
pnpm run tauri:dev:pilot       # компьютер
pnpm run android:dev:pilot     # Android: сначала перенаправьте сокет, см. docs/AndroidDevelopment.md
pnpm run ios:dev:pilot         # симулятор iOS
```

После запуска приложения откройте другой терминал и выполните основные шаги:

```bash
tauri-pilot ping
tauri-pilot snapshot -i
tauri-pilot click @e3          # используйте ref из текущего снимка
tauri-pilot diff -i
tauri-pilot logs --level error
```

Перед взаимодействием сделайте снимок и выполняйте по одному действию за раз. После асинхронных обновлений используйте `wait`, а для проверки отдавайте предпочтение `assert`. Агент с поддержкой MCP может зарегистрировать `tauri-pilot mcp` как stdio-сервер.

**Портативные сборки**: `pnpm run tauri:build:portable` (результат сохраняется в `release/`). Чтобы включить портативный режим, создайте файл `portable.flag` рядом с исполняемым файлом.

**FasTools**: рекомендуемый набор инструментов для разработки и диагностики развёртывания. Сборка выполняется командой `pnpm run fastools:build`, запуск — `pnpm run fastools:run`.

Подробности для отдельных платформ приведены в [docs/AndroidDevelopment.md](docs/AndroidDevelopment.md) и [docs/iOSDevelopment.md](docs/iOSDevelopment.md).

</details>

## Документация

- [docs/FrontendGuide.md](docs/FrontendGuide.md): архитектура фронтенда и руководство по расширениям
- [docs/FrontendHostContract.md](docs/FrontendHostContract.md): публичный контракт слоя хоста
- [docs/BackendStructure.md](docs/BackendStructure.md): Clean Architecture бэкенда и границы crate
- [docs/CurrentState/](docs/CurrentState/README.md): текущее состояние реализованных модулей

## Участие в разработке

Мы принимаем сообщения о проблемах и Pull Request. Перед началом прочитайте [CONTRIBUTING.md](CONTRIBUTING.md). Если исправление не срочное, выбирайте целевой веткой `dev`.

## Благодарности и лицензия

Особая благодарность проекту с открытым исходным кодом [TauriTavern](https://github.com/Darkatse/TauriTavern) за его основополагающий вклад, а также [SillyTavern](https://github.com/SillyTavern/SillyTavern), [Tauri](https://tauri.app/) и проектам экосистемы — [Cocktail](https://github.com/Lianues/cocktail), [Tavern-Helper](https://github.com/N0VI028/JS-Slash-Runner), [LittleWhiteBox](https://github.com/RT15548/LittleWhiteBox), [MikTik](https://github.com/Darkatse/MikTik) и [@LeenHawk](https://github.com/LeenHawk) за порт на HarmonyOS.

Проект распространяется по лицензии [AGPL-3.0](LICENSE), которая относится к тому же семейству лицензий, что и лицензия SillyTavern.

[![Contributors](https://contrib.rocks/image?repo=exynos967/LumenTavern)](https://github.com/exynos967/LumenTavern/graphs/contributors)

<p align="center"><sub><em>Сделано с вниманием к деталям ❤️ — LumenTavern</em></sub></p>
