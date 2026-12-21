---
name: tt-extensions
description: Built-in extensions and native community-card runtimes in TauriTavern — inspecting and enabling system extensions, why unsandboxed third-party SillyTavern JS extensions are retired, and how EJS prompt templates, floor interactive HTML cards, and Tavern Helper / MVU background scripts run natively here. Read it for any question or problem that involves extensions or card scripts.
license: AGPL-3.0
---

# Extensions and Native Card Runtimes in TauriTavern

## How extensions run here

- **Built-in (`system`) extensions only.** TauriTavern ships built-in extensions under `/scripts/extensions/<name>/` and loads them in the page via `/scripts/extensions.js`. There is no SillyTavern Node server, so Node server plugins cannot run.
- **Unsandboxed third-party JS extensions are retired.** Installing or loading arbitrary SillyTavern `third-party/*` JS extensions from Git or user folders is no longer supported. Community card workflows that previously relied on JS-Slash-Runner, LittleWhiteBox, MagVarUpdate (MVU) or ST-Prompt-Template are handled by TauriTavern's native isolated runtimes instead.
- **External tools.** External integrations (such as image generation or custom workflows) connect through MCP servers (`references/API/MCP.md` in the tt-docs skill) or Skills (`references/API/Skill.md` in the tt-docs skill).

## Inspecting built-in extensions

From the page:

- **List**: `await (await fetch('/api/extensions/discover')).json()` returns `[{ name, type: 'system' }]`.
- **Manifest**: `SillyTavern.getContext().getExtensionManifest('<name>')` gives the display name, `version`, `js`, `css`, `loading_order` and requirements.
- **Enabled or not**: disabled extensions are listed in `SillyTavern.getContext().extensionSettings.disabledExtensions`.
- **Settings**: `extensionSettings[<key>]`, where each built-in extension chooses its own key.
- **Enable or disable**: managed in Manage extensions (`#extensions_details`). Changes apply when the dialog closes and reload the page — ask the user first.

## What TauriTavern provides natively

- **Prompt templates (replaces ST-Prompt-Template).** EJS templates (`<% %>`), `getvar`/`setvar`, `getwi` and `@INJECT` directives run natively in the Rust QuickJS prompt-template engine without page DOM dependencies.
- **Floor interactive cards (replaces JS-Slash-Runner / LittleWhiteBox HTML frontends).** Interactive HTML/JS message cards render inside sandboxed iframes (without `allow-same-origin`) bridged over `MessagePort`, coordinated with `ChatSurface` virtualization.
- **Background scripts & MVU (replaces JS-Slash-Runner global/preset/character scripts).** Scripts imported with character cards or presets run in isolated headless script sandboxes managed in TauriTavern's Script Manager, with explicit per-script hash approval and native script button bars.
- **Compatibility.** lodash as `window._`; polyfills for older mobile WebViews (`window.__TAURITAVERN_MOBILE_RUNTIME_COMPAT__`).
- **ChatSurface.** TauriTavern owns chat rendering. Chat DOM Virtualization is on by default (`chat_virtualization_enabled` in TauriTavern settings); `ChatSurface` manages message mounting and iframe activation through registered renderer participants.
- **Long chats.** Code reading the chat from the page only sees rendered messages; the full chat is `SillyTavern.getContext().chat`.
- **References** in the tt-docs skill: `references/CurrentState/ThirdPartyExtensions.md`, `references/FrontendHostContract.md` and `references/API/ChatSurface.md`.

## Troubleshooting community cards (MVU & EJS)

### MagVarUpdate (MVU) character cards

- **What a card needs**:
  - a regex that removes `<UpdateVariable>…</UpdateVariable>` from what is shown and sent;
  - a regex that removes `<StatusPlaceHolderImpl/>` from what the model sees, so the placeholder still shows as the status bar;
  - a world info entry that gives the model `{{get_message_variable::stat_data}}`;
  - world info entries marked `[InitVar]` holding the initial values.
- **State.** Message variables live in chat/message state (`chat[i].variables[chat[i].swipe_id].stat_data`, with `schema` alongside).
- **When the status bar does not update**, check in this order:
  1. Did the last reply contain an update at all (`<UpdateVariable>` or `_.set(`)? If not, the model did not follow the card's instructions; that is a prompt problem.
  2. Are the card's scripts approved and enabled in Script Manager?
  3. Does the card have an `[InitVar]` entry, and is the variable world info entry present exactly once?
  4. Are floor interactive HTML cards enabled and rendering without sandbox violations?
