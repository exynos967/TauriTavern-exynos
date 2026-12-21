// @ts-check

const PRIVACY_WARNING_TEXT = 'For privacy reasons, your API key will be hidden after you click \'Connect\'.';
const CONNECT_PLACEHOLDER = '-- Connect to the API --';

/** @type {ReadonlyArray<readonly [string, string]>} */
const OPENROUTER_QUANTIZATIONS = [
    ['int4', 'Integer (4 bit)'],
    ['int8', 'Integer (8 bit)'],
    ['fp4', 'Floating point (4 bit)'],
    ['fp6', 'Floating point (6 bit)'],
    ['fp8', 'Floating point (8 bit)'],
    ['fp16', 'Floating point (16 bit)'],
    ['bf16', 'Brain floating point (16 bit)'],
    ['fp32', 'Floating point (32 bit)'],
    ['unknown', 'Unknown'],
];

/**
 * @param {string} value
 * @returns {string}
 */
function esc(value) {
    return String(value)
        .replace(/&/g, '&amp;')
        .replace(/"/g, '&quot;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;');
}

/**
 * @param {Array<string | [string, string, Record<string, string>?] | { group: string, id?: string, options?: Array<string | [string, string, Record<string, string>?]> }>} items
 * @returns {string}
 */
function renderOptions(items) {
    return items.map((item) => {
        if (typeof item === 'string') {
            const safe = esc(item);
            return `<option value="${safe}">${safe}</option>`;
        }
        if (Array.isArray(item)) {
            const [val, text, attrs] = item;
            const attrStr = attrs
                ? Object.entries(attrs).map(([k, v]) => ` ${k}="${esc(v)}"`).join('')
                : '';
            return `<option value="${esc(val)}"${attrStr}>${esc(text)}</option>`;
        }
        const idAttr = item.id ? ` id="${esc(item.id)}"` : '';
        const inner = item.options?.length ? renderOptions(item.options) : '';
        return `<optgroup${idAttr} label="${esc(item.group)}">${inner}</optgroup>`;
    }).join('');
}

/**
 * Renders the standard API key heading + input + manage-api-keys button + privacy warning block.
 * @param {object} spec
 * @param {string} spec.id
 * @param {string} [spec.name]
 * @param {string} [spec.dataKey]
 * @param {string} spec.label
 * @param {string} [spec.labelI18n]
 * @param {boolean} [spec.noLabelI18n]
 * @param {string} [spec.labelHref]
 * @param {string} [spec.docsHref]
 * @param {string} [spec.docsId]
 * @param {boolean} [spec.optionalSmall]
 * @param {boolean} [spec.useLabelTag]
 * @param {string} [spec.inputClass]
 * @param {string} [spec.dataSetting]
 * @param {string} [spec.beforeInputHtml]
 * @param {string} [spec.afterInputHtml]
 * @param {string} [spec.warningText]
 * @param {string} [spec.extraWarningHtml]
 * @returns {string}
 */
function renderApiKeyBlock(spec) {
    const {
        id,
        name = id,
        dataKey = name,
        label,
        labelI18n = label,
        noLabelI18n = false,
        labelHref,
        docsHref,
        docsId,
        optionalSmall = false,
        useLabelTag = false,
        inputClass = 'text_pole flex1',
        dataSetting,
        beforeInputHtml = '',
        afterInputHtml = '',
        warningText = PRIVACY_WARNING_TEXT,
        extraWarningHtml = '',
    } = spec;

    const labelId = `${id}_label`;
    const descId = `${id}_description`;
    const i18nAttr = noLabelI18n ? '' : ` data-i18n="${esc(labelI18n)}"`;
    const labelSpan = `<span id="${esc(labelId)}"${i18nAttr}>${esc(label)}</span>`;

    let headingHtml;
    if (useLabelTag) {
        headingHtml = `<label for="${esc(id)}"${i18nAttr}>${esc(label)}:</label>`;
    } else if (labelHref) {
        headingHtml = `<h4><a href="${esc(labelHref)}" target="_blank" rel="noopener noreferrer">${labelSpan}</a></h4>`;
    } else if (docsHref) {
        const dId = docsId || `${id}_docs`;
        headingHtml = `<h4>${labelSpan}<a href="${esc(docsHref)}" class="notes-link" target="_blank" id="${esc(dId)}" aria-label="Docs" aria-labelledby="${esc(dId)} ${esc(labelId)}" data-i18n="[aria-label]Docs"><span class="fa-solid fa-circle-question note-link-span"></span></a></h4>`;
    } else if (optionalSmall) {
        headingHtml = `<h4>${labelSpan} <small data-i18n="(Optional)">(Optional)</small></h4>`;
    } else {
        headingHtml = `<h4>${labelSpan}</h4>`;
    }

    const nameAttr = name ? ` name="${esc(name)}"` : '';
    const settingAttr = dataSetting ? ` data-setting="${esc(dataSetting)}"` : '';
    const labelledByAttr = useLabelTag ? '' : ` aria-labelledby="${esc(labelId)}"`;

    return `${headingHtml}${beforeInputHtml}<div class="flex-container"><input id="${esc(id)}"${nameAttr}${settingAttr} class="${esc(inputClass)}" value="" type="text" autocomplete="off"${labelledByAttr} aria-describedby="${esc(descId)}"><div title="Manage API keys" data-i18n="[title]Manage API keys" class="menu_button fa-solid fa-key fa-fw manage-api-keys" data-key="${esc(dataKey)}"></div></div>${afterInputHtml}<div data-for="${esc(id)}" class="neutral_warning" data-i18n="${esc(warningText)}" id="${esc(descId)}">${esc(warningText)}</div>${extraWarningHtml}`;
}

/**
 * @param {object} spec
 * @param {string} spec.id
 * @param {string} [spec.name]
 * @param {string} spec.history
 * @param {string} [spec.label]
 * @param {string} [spec.labelI18n]
 * @param {string} spec.example
 * @returns {string}
 */
function renderServerUrlBlock(spec) {
    const {
        id,
        name,
        history,
        label = 'API URL',
        labelI18n = 'API url',
        example,
    } = spec;
    const labelId = `${id}_label`;
    const descId = `${id}_description`;
    const nameAttr = name ? ` name="${esc(name)}"` : '';
    const exampleText = `Example: ${example}`;
    return `<div class="flex1"><h4><span data-i18n="${esc(labelI18n)}" id="${esc(labelId)}">${esc(label)}</span></h4><small data-i18n="${esc(exampleText)}" id="${esc(descId)}">${esc(exampleText)}</small><input id="${esc(id)}"${nameAttr} class="text_pole wide100p" value="" autocomplete="off" data-server-history="${esc(history)}" aria-labelledby="${esc(labelId)}" aria-describedby="${esc(descId)}"></div>`;
}

/**
 * @param {object} spec
 * @param {string} spec.id
 * @param {string} spec.label
 * @param {string} [spec.labelI18n]
 * @param {boolean} [spec.noLabelI18n]
 * @param {boolean} [spec.wrapDiv]
 * @param {string} [spec.wrapClass]
 * @param {boolean} [spec.flexSelect]
 * @param {string} [spec.selectClass]
 * @param {string} [spec.dataSetting]
 * @param {boolean} [spec.emptySelect]
 * @param {string} [spec.placeholderText]
 * @param {boolean} [spec.placeholderDisabled]
 * @param {Array<any>} [spec.options]
 * @param {string} [spec.beforeSelectHtml]
 * @param {string} [spec.afterSelectHtml]
 * @returns {string}
 */
function renderModelSelectBlock(spec) {
    const {
        id,
        label,
        labelI18n = label,
        noLabelI18n = false,
        wrapDiv = true,
        wrapClass = '',
        flexSelect = false,
        selectClass = '',
        dataSetting,
        emptySelect = false,
        placeholderText = CONNECT_PLACEHOLDER,
        placeholderDisabled = false,
        options,
        beforeSelectHtml = '',
        afterSelectHtml = '',
    } = spec;

    const labelId = `${id}_label`;
    const i18nAttr = noLabelI18n ? '' : ` data-i18n="${esc(labelI18n)}"`;
    const classAttr = selectClass ? ` class="${esc(selectClass)}"` : '';
    const settingAttr = dataSetting ? ` data-setting="${esc(dataSetting)}"` : '';

    let optionsHtml = '';
    if (options) {
        optionsHtml = renderOptions(options);
    } else if (!emptySelect) {
        const disabledAttr = placeholderDisabled ? ' disabled selected' : '';
        optionsHtml = `<option value=""${disabledAttr} data-i18n="${esc(placeholderText)}">${esc(placeholderText)}</option>`;
    }

    const selectHtml = `<select id="${esc(id)}"${settingAttr}${classAttr} aria-labelledby="${esc(labelId)}">${optionsHtml}</select>`;
    const selectContainer = flexSelect ? `<div class="flex-container">${selectHtml}</div>` : selectHtml;
    const inner = `<h4><span${i18nAttr} id="${esc(labelId)}">${esc(label)}</span></h4>${beforeSelectHtml}${selectContainer}${afterSelectHtml}`;

    if (!wrapDiv) {
        return inner;
    }
    const divClassAttr = wrapClass ? ` class="${esc(wrapClass)}"` : '';
    return `<div${divClassAttr}>${inner}</div>`;
}

/**
 * @param {string} id
 * @param {string} label
 * @param {Array<[string, string, boolean?]>} options
 * @param {boolean} [noLabelI18n]
 * @returns {string}
 */
function renderSimpleSelect(id, label, options, noLabelI18n = false) {
    const labelId = `${id}_label`;
    const i18nAttr = noLabelI18n ? '' : ` data-i18n="${esc(label)}"`;
    const optHtml = options.map(([val, text, skipI18n]) => {
        const oi = skipI18n ? '' : ` data-i18n="${esc(text)}"`;
        return `<option value="${esc(val)}"${oi}>${esc(text)}</option>`;
    }).join('');
    return `<h4><span${i18nAttr} id="${esc(labelId)}">${esc(label)}</span></h4><select id="${esc(id)}" aria-labelledby="${esc(labelId)}">${optHtml}</select>`;
}

/**
 * @param {'text' | 'chat'} mode
 * @returns {{ creditsHtml: string, providersAndQuantHtml: string }}
 */
function renderOpenRouterSharedParts(mode) {
    const isChat = mode === 'chat';
    const providersId = isChat ? 'openrouter_providers_chat' : 'openrouter_providers_text';
    const warningId = isChat ? 'openrouter_provider_warning_chat' : 'openrouter_provider_warning_text';
    const fallbackId = isChat ? 'openrouter_allow_fallbacks' : 'openrouter_allow_fallbacks_textgenerationwebui';
    const quantId = isChat ? 'openrouter_quantizations_chat' : 'openrouter_quantizations_text';
    const fallbackLabelClass = isChat ? 'checkbox_label marginTopBot5' : 'checkbox_label';
    const fallbackTitle = 'Automatically chooses an alternative provider if chosen providers can\'t serve your request.';

    const creditsHtml = `<div><small data-i18n="Click Authorize below or get the key from">Click "Authorize" below or get the key from </small><a target="_blank" href="https://openrouter.ai/keys/">OpenRouter</a>.<br><a href="https://openrouter.ai/settings/credits" target="_blank" class="openrouter_view_credits" data-i18n="View Remaining Credits">View Remaining Credits</a><span class="openrouter_credits_display marginLeft5"></span></div>`;

    const chatFallbackModels = isChat
        ? `<label for="openrouter_use_fallback" class="checkbox_label marginTopBot5" data-i18n="[title]Allow fallback routes Description" title="Automatically chooses an alternative model if the chosen model can't serve your request."><input id="openrouter_use_fallback" type="checkbox" title="Automatically chooses an alternative model if the chosen model can't serve your request." data-i18n="[title]Allow fallback routes Description"><span data-i18n="Allow fallback models">Allow fallback models</span></label>`
        : '';

    const chatInstructHint = isChat
        ? `<small class="marginTopBot5"><i class="fa-solid fa-lightbulb"></i> <span data-i18n="To use instruct formatting, switch to OpenRouter under Text Completion API.">To use instruct formatting, switch to OpenRouter under Text Completion API.</span></small>`
        : '';

    const quantOptions = OPENROUTER_QUANTIZATIONS
        .map(([val, text]) => `<option data-i18n="${esc(text)}" value="${esc(val)}">${esc(text)}</option>`)
        .join('');

    const providersAndQuantHtml = `${chatFallbackModels}<div><h4><span data-i18n="Model Providers" id="${providersId}_label">Model Providers</span> <i id="${warningId}" class="fa-solid fa-circle-exclamation displayNone" title="Deselect inapplicable provider(s) or select an applicable provider to avoid a 404 error."></i></h4><select id="${providersId}" class="openrouter_providers" multiple="" aria-labelledby="${providersId}_label"></select><label class="${fallbackLabelClass}" data-i18n="[title]${esc(fallbackTitle)}" for="${fallbackId}" title="${esc(fallbackTitle)}"><input id="${fallbackId}" type="checkbox" title="${esc(fallbackTitle)}" data-i18n="[title]${esc(fallbackTitle)}"><span data-i18n="Allow fallback providers">Allow fallback providers</span></label></div>${chatInstructHint}<div><h4><span data-i18n="Model Quantizations" id="${quantId}_label">Model Quantizations</span></h4><select id="${quantId}" class="openrouter_quantizations" multiple="" aria-labelledby="${quantId}_label">${quantOptions}</select></div>`;

    return { creditsHtml, providersAndQuantHtml };
}

// ---------------------------------------------------------------------------
// Text Completion Provider Schemas
// ---------------------------------------------------------------------------

const FEATHERLESS_EXTRA_HTML = `<hr><h4 data-i18n="Featherless Model Selection">Featherless Model Selection</h4><div class="flex-container wide100p flexGap10"><div class="flex1 overflowHidden wide100p"><div class="flex-container marginBot10 alignitemscenter"><input id="featherless_model_search_bar" class="text_pole width100p flex1 margin0" type="search" data-i18n="[placeholder]Search...;[aria-label]Search models..." placeholder="Search..." aria-label="Search models..."><select id="featherless_model_sort_order" class="margin0 text_pole" aria-label="Model Sorting" data-i18n="[aria-label]Model Sorting"><option value="search" data-i18n="Search" hidden>A-Z</option><option value="asc">A-Z</option><option value="desc">Z-A</option><option data-i18n="Date Asc" value="date_asc">Date Asc</option><option data-i18n="Date Desc" value="date_desc">Date Desc</option></select><select id="featherless_category_selection" class="text_pole" aria-label="Category" data-i18n="[aria-label]category"><option value="" disabled selected data-i18n="category">category</option><option value="Top" data-i18n="Top">Top</option><option value="New" data-i18n="New">New</option><option value="All" data-i18n="All">All</option></select><select id="featherless_class_selection" class="text_pole" aria-label="Model class" data-i18n="[aria-label]Model class"><option value="" selected data-i18n="All Classes">All Classes</option></select><div id="featherless_model_pagination_container" class="flex1"></div><i id="featherless_model_grid_toggle" class="fa-solid fa-table-cells-large menu_button" data-i18n="[title]Toggle grid view" title="Toggle grid view"></i></div><div id="featherless_model_card_block" data-i18n="[no_desc_text]No model description" no_desc_text="[No description]"></div></div></div><select id="featherless_model" class="displayNone" aria-label="Featherless Model" data-i18n="[aria-label]Featherless Model"><option value="" data-i18n="-- Connect to the API --">-- Connect to the API --</option></select>`;

const TABBY_MODEL_AFTER_HTML = `<div class="marginTopBot5"><i class="fa-solid fa-flask"></i> <span data-i18n="Experimental feature. Use at your own risk.">Experimental feature. Use at your own risk.</span></div><div class="marginTopBot5"><small><i class="fa-solid fa-lightbulb"></i> &nbsp;<span data-i18n="Tabby model hint prefix"></span><code>inline_model_loading: True</code> <span data-i18n="must be set in Tabby's config.yml to switch models.">must be set in Tabby's config.yml to switch models.</span> <b data-i18n="Use an admin API key.">Use an admin API key.</b></small></div><div id="tabby_download_model" class="menu_button menu_button_icon"><i class="fa-solid fa-download"></i><span data-i18n="Download">Download</span></div>`;

const OLLAMA_MODEL_AFTER_HTML = `<div id="ollama_download_model" class="menu_button menu_button_icon"><i class="fa-solid fa-download"></i><span data-i18n="Download">Download</span></div>`;

function buildTextGenFormsHtml() {
    const orText = renderOpenRouterSharedParts('text');

    /** @type {Array<{ type: string, cls?: string, headerHtml?: string, apiKey?: any, serverUrl?: any, modelSelect?: any, extraHtml?: string }>} */
    const specs = [
        {
            type: 'togetherai',
            cls: 'flex-container flexFlowColumn',
            apiKey: { id: 'api_key_togetherai', label: 'TogetherAI API Key' },
            modelSelect: { id: 'model_togetherai_select', label: 'TogetherAI Model' },
        },
        {
            type: 'openrouter',
            cls: 'flex-container flexFlowColumn',
            apiKey: {
                id: 'api_key_openrouter-tg',
                name: 'api_key_openrouter',
                dataKey: 'api_key_openrouter',
                label: 'OpenRouter API Key',
                inputClass: 'text_pole flex1 api_key_openrouter',
                beforeInputHtml: orText.creditsHtml,
            },
            modelSelect: { id: 'openrouter_model', label: 'OpenRouter Model' },
            extraHtml: orText.providersAndQuantHtml,
        },
        {
            type: 'infermaticai',
            cls: 'flex-container flexFlowColumn',
            apiKey: { id: 'api_key_infermaticai', label: 'InfermaticAI API Key' },
            modelSelect: { id: 'model_infermaticai_select', label: 'InfermaticAI Model' },
        },
        {
            type: 'dreamgen',
            cls: 'flex-container flexFlowColumn',
            apiKey: { id: 'api_key_dreamgen', label: 'DreamGen API key', docsHref: 'https://docs.sillytavern.app/usage/api-connections/dreamgen/' },
            modelSelect: { id: 'model_dreamgen_select', label: 'DreamGen Model' },
        },
        {
            type: 'mancer',
            cls: 'flex-container flexFlowColumn',
            apiKey: { id: 'api_key_mancer', label: 'Mancer API key', docsHref: 'https://mancer.tech/', inputClass: 'text_pole flex1 wide100p' },
            modelSelect: { id: 'mancer_model', label: 'Mancer Model', wrapClass: 'flex1' },
        },
        {
            type: 'generic',
            cls: 'flex-container flexFlowColumn',
            apiKey: { id: 'api_key_generic', label: 'API key (optional)', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'generic_api_url_text', name: 'generic_api_url', history: 'generic', label: 'Server URL', labelI18n: 'Server url', example: 'http://127.0.0.1:5000' },
            extraHtml: '<datalist id="generic_model_fill"></datalist><input id="generic_model_textgenerationwebui" list="generic_model_fill" class="text_pole wide100p" placeholder="Model ID (optional)" data-i18n="[placeholder]Model ID (optional);[aria-label]Model ID (optional)" type="text" aria-label="Model ID (optional)">',
        },
        {
            type: 'ooba',
            cls: 'flex-container flexFlowColumn',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://github.com/oobabooga/text-generation-webui" target="_blank">oobabooga/text-generation-webui</a><div><span data-i18n="Make sure you run it with">Make sure you run it with</span> <code>--api</code> <span data-i18n="flag">flag</span></div></div>',
            apiKey: { id: 'api_key_ooba', label: 'API key (optional)', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'textgenerationwebui_api_url_text', name: 'textgenerationwebui_api_url', history: 'ooba_blocking', label: 'Server URL', labelI18n: 'Server url', example: 'http://127.0.0.1:5000' },
            extraHtml: '<input id="custom_model_textgenerationwebui" class="text_pole wide100p" placeholder="Custom model (optional)" data-i18n="[placeholder]Custom model (optional);[aria-label]Custom model (optional)" type="text" aria-label="Custom model (optional)">',
        },
        {
            type: 'featherless',
            cls: 'flex-container flexFlowColumn',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://featherless.ai/models/" target="_blank" rel="noopener noreferrer">featherless.ai</a></div>',
            apiKey: { id: 'api_key_featherless', label: 'API key', labelI18n: 'API key (optional)', inputClass: 'text_pole flex1 wide100p' },
            extraHtml: FEATHERLESS_EXTRA_HTML,
        },
        {
            type: 'vllm',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://github.com/vllm-project/vllm" target="_blank" data-i18n="vllm-project/vllm">vllm-project/vllm (OpenAI API wrapper mode)</a></div>',
            apiKey: { id: 'api_key_vllm', label: 'vLLM API key', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'vllm_api_url_text', history: 'vllm', example: 'http://127.0.0.1:8000' },
            modelSelect: { id: 'vllm_model', label: 'vLLM Model' },
        },
        {
            type: 'huggingface',
            apiKey: { id: 'api_key_huggingface', label: 'HuggingFace Token', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'huggingface_api_url_text', history: 'huggingface', label: 'Endpoint URL', labelI18n: 'Endpoint URL', example: 'https://****.endpoints.huggingface.cloud' },
        },
        {
            type: 'aphrodite',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://github.com/PygmalionAI/aphrodite-engine" target="_blank" data-i18n="PygmalionAI/aphrodite-engine">PygmalionAI/aphrodite-engine (OpenAI API wrapper mode)</a></div>',
            apiKey: { id: 'api_key_aphrodite', label: 'Aphrodite API key', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'aphrodite_api_url_text', history: 'aphrodite', example: 'http://127.0.0.1:5000' },
            modelSelect: { id: 'aphrodite_model', label: 'Aphrodite Model' },
        },
        {
            type: 'llamacpp',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://github.com/ggml-org/llama.cpp/blob/master/README.md#llama-server" target="_blank" data-i18n="ggml-org/llama.cpp">ggml-org/llama.cpp (inference server)</a></div>',
            apiKey: { id: 'api_key_llamacpp', label: 'API key (optional)', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'llamacpp_api_url_text', history: 'llamacpp', example: 'http://127.0.0.1:8080' },
            modelSelect: { id: 'llamacpp_model', label: 'llama.cpp Model' },
        },
        {
            type: 'ollama',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://github.com/ollama/ollama" target="_blank">ollama/ollama</a></div>',
            serverUrl: { id: 'ollama_api_url_text', history: 'ollama', example: 'http://127.0.0.1:11434' },
            modelSelect: { id: 'ollama_model', label: 'Ollama Model', wrapClass: 'flex1', afterSelectHtml: OLLAMA_MODEL_AFTER_HTML },
        },
        {
            type: 'tabby',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://github.com/theroyallab/tabbyAPI" target="_blank">theroyallab/tabbyAPI</a></div>',
            apiKey: { id: 'api_key_tabby', label: 'Tabby API key', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'tabby_api_url_text', history: 'tabby', example: 'http://127.0.0.1:5000' },
            modelSelect: { id: 'tabby_model', label: 'Tabby Model', wrapClass: 'flex1', afterSelectHtml: TABBY_MODEL_AFTER_HTML },
        },
        {
            type: 'koboldcpp',
            headerHtml: '<div class="flex-container flexFlowColumn"><a href="https://github.com/LostRuins/koboldcpp" target="_blank">LostRuins/koboldcpp</a></div>',
            apiKey: { id: 'api_key_koboldcpp', label: 'koboldcpp API key (optional)', inputClass: 'text_pole flex1 wide100p' },
            serverUrl: { id: 'koboldcpp_api_url_text', history: 'koboldcpp', example: 'http://127.0.0.1:5001' },
        },
    ];

    return specs.map((spec) => {
        const clsAttr = spec.cls ? ` class="${spec.cls}"` : '';
        const body = [
            spec.headerHtml || '',
            spec.apiKey ? renderApiKeyBlock(spec.apiKey) : '',
            spec.serverUrl ? renderServerUrlBlock(spec.serverUrl) : '',
            spec.modelSelect ? renderModelSelectBlock(spec.modelSelect) : '',
            spec.extraHtml || '',
        ].join('');
        return `<div data-tg-type="${esc(spec.type)}"${clsAttr}>${body}</div>`;
    }).join('');
}

// ---------------------------------------------------------------------------
// Chat Completion Static Model Catalogs & Provider Schemas
// ---------------------------------------------------------------------------

const OPENAI_STATIC_MODELS = [
    { group: 'GPT-6', options: ['gpt-6.3-astra', 'gpt-6.2-astra', 'gpt-6.2-sol', 'gpt-6-astra', 'gpt-6.1-sol', 'gpt-6.1-terra', 'gpt-6-sol', 'gpt-6-luna'] },
    { group: 'GPT-5.6', options: ['gpt-5.6', 'gpt-5.6-sol', 'gpt-5.6-terra', 'gpt-5.6-luna'] },
    { group: 'GPT-5.5', options: ['gpt-5.5', 'gpt-5.5-2026-04-23'] },
    { group: 'GPT-5.4', options: ['gpt-5.4', 'gpt-5.4-2026-03-05', 'gpt-5.4-mini', 'gpt-5.4-mini-2026-03-17', 'gpt-5.4-nano', 'gpt-5.4-nano-2026-03-17'] },
    { group: 'GPT-5.3', options: ['gpt-5.3-chat-latest'] },
    { group: 'GPT-5.2', options: ['gpt-5.2', 'gpt-5.2-2025-12-11', 'gpt-5.2-chat-latest'] },
    { group: 'GPT-5.1', options: ['gpt-5.1', 'gpt-5.1-2025-11-13', 'gpt-5.1-chat-latest'] },
    { group: 'GPT-5', options: ['gpt-5', 'gpt-5-2025-08-07', 'gpt-5-chat-latest', 'gpt-5-mini', 'gpt-5-mini-2025-08-07', 'gpt-5-nano', 'gpt-5-nano-2025-08-07'] },
    { group: 'GPT-4o', options: ['gpt-4o', 'gpt-4o-2024-11-20', 'gpt-4o-2024-08-06', 'gpt-4o-2024-05-13', 'chatgpt-4o-latest'] },
    { group: 'GPT-4o mini', options: ['gpt-4o-mini', 'gpt-4o-mini-2024-07-18'] },
    { group: 'GPT-4.1', options: ['gpt-4.1', 'gpt-4.1-2025-04-14', 'gpt-4.1-mini', 'gpt-4.1-mini-2025-04-14', 'gpt-4.1-nano', 'gpt-4.1-nano-2025-04-14'] },
    { group: 'o1', options: ['o1', 'o1-2024-12-17', 'o1-mini', 'o1-mini-2024-09-12', 'o1-preview', 'o1-preview-2024-09-12'] },
    { group: 'o3', options: ['o3', 'o3-2025-04-16', 'o3-mini', 'o3-mini-2025-01-31'] },
    { group: 'o4', options: ['o4-mini', 'o4-mini-2025-04-16'] },
    { group: 'GPT-4.5', options: ['gpt-4.5-preview', 'gpt-4.5-preview-2025-02-27'] },
    { group: 'GPT-4 Turbo and GPT-4', options: ['gpt-4-turbo', 'gpt-4-turbo-2024-04-09', 'gpt-4-turbo-preview', ['gpt-4-0125-preview', 'gpt-4-0125-preview (2024)'], ['gpt-4-1106-preview', 'gpt-4-1106-preview (2023)'], 'gpt-4', ['gpt-4-0613', 'gpt-4-0613 (2023)'], ['gpt-4-0314', 'gpt-4-0314 (2023)']] },
    { group: 'GPT-3.5 Turbo', options: ['gpt-3.5-turbo', ['gpt-3.5-turbo-0125', 'gpt-3.5-turbo-0125 (2024)'], ['gpt-3.5-turbo-1106', 'gpt-3.5-turbo-1106 (2023)'], 'gpt-3.5-turbo-instruct'] },
    { group: 'Other', options: ['babbage-002', 'davinci-002'] },
    { group: 'External', id: 'openai_external_category', options: [] },
];

const CLAUDE_STATIC_MODELS = [{
    group: 'Versions',
    options: [
        'claude-fable-5-2', 'claude-fable-5-1', 'claude-fable-5',
        'claude-mythos-5-2', 'claude-mythos-5-1', 'claude-mythos-5',
        'claude-opus-5-5', 'claude-opus-5', 'claude-sonnet-5-5', 'claude-sonnet-5', 'claude-haiku-5-5',
        'claude-opus-4-8', 'claude-opus-4-7', 'claude-opus-4-6', 'claude-opus-4-5', 'claude-opus-4-5-20251101',
        'claude-sonnet-4-6', 'claude-sonnet-4-5', 'claude-sonnet-4-5-20250929',
        'claude-haiku-4-5', 'claude-haiku-4-5-20251001',
        'claude-opus-4-1', 'claude-opus-4-1-20250805', 'claude-opus-4-0', 'claude-opus-4-20250514',
        'claude-sonnet-4-0', 'claude-sonnet-4-20250514',
        'claude-3-7-sonnet-latest', 'claude-3-7-sonnet-20250219',
        'claude-3-5-sonnet-latest', 'claude-3-5-sonnet-20241022', 'claude-3-5-sonnet-20240620',
        'claude-3-5-haiku-latest', 'claude-3-5-haiku-20241022',
        'claude-3-opus-20240229', 'claude-3-haiku-20240307',
    ],
}];

const AI21_STATIC_MODELS = [
    { group: 'Jamba (Latest)', options: ['jamba-mini', 'jamba-large'] },
    { group: 'Jamba 1.7', options: ['jamba-1.7-mini', 'jamba-1.7-large'] },
    { group: 'Jamba 1.6 (Deprecated)', options: ['jamba-1.6-mini', 'jamba-1.6-large'] },
    { group: 'Jamba 1.5 (Deprecated)', options: ['jamba-1.5-mini', 'jamba-1.5-large'] },
    { group: 'Jamba-Instruct (Deprecated)', options: ['jamba-instruct-preview'] },
];

const GEMINI_SHARED_GROUPS = [
    { group: 'Gemini 4', options: ['gemini-4-carbon', 'gemini-4-neon', 'gemini-4-argon', 'gemini-4-hydrogen', 'gemini-helium'] },
    { group: 'Gemini 3.8', options: ['gemini-3.8-flash'] },
    { group: 'Gemini 3.7', options: ['gemini-3.7-flash'] },
    { group: 'Gemini 3.6', options: ['gemini-3.6-flash'] },
    { group: 'Gemini 3.5', options: ['gemini-3.5-flash', 'gemini-3.5-flash-lite'] },
    { group: 'Gemini 3.1', options: ['gemini-3.1-pro-preview', 'gemini-3.1-flash-lite', 'gemini-3.1-flash-image'] },
    { group: 'Gemini 3.0', options: ['gemini-3-pro-image', 'gemini-3-flash-preview'] },
    { group: 'Gemini 2.5', options: ['gemini-2.5-pro', 'gemini-2.5-flash', 'gemini-2.5-flash-lite', 'gemini-2.5-flash-image'] },
];

const GOOGLE_STATIC_MODELS = [
    ...GEMINI_SHARED_GROUPS,
    { group: 'Gemini 2.0', options: [['gemini-2.0-flash-001', 'gemini-2.0-flash-001 (deprecated)'], ['gemini-2.0-flash', 'gemini-2.0-flash (deprecated)'], ['gemini-2.0-flash-lite-001', 'gemini-2.0-flash-lite-001 (deprecated)'], ['gemini-2.0-flash-lite', 'gemini-2.0-flash-lite (deprecated)']] },
    { group: 'Gemma', options: ['gemma-4-31b-it', 'gemma-4-26b-a4b-it', 'gemma-3n-e4b-it', 'gemma-3n-e2b-it', 'gemma-3-27b-it', 'gemma-3-12b-it', 'gemma-3-4b-it', 'gemma-3-1b-it'] },
    { group: 'LearnLM', options: ['learnlm-2.0-flash-experimental'] },
    { group: 'Robotics-ER', options: ['gemini-robotics-er-1.5-preview'] },
    { group: 'Other', id: 'google_other_models', options: [] },
];

const VERTEX_CLAUDE_MODELS = [
    'claude-fable-5-2', 'claude-fable-5-1', 'claude-fable-5',
    'claude-opus-5-5', 'claude-opus-5', 'claude-sonnet-5-5', 'claude-sonnet-5', 'claude-haiku-5-5',
    'claude-opus-4-8', 'claude-opus-4-7', 'claude-opus-4-6', 'claude-sonnet-4-6',
    'claude-opus-4-5@20251101', 'claude-sonnet-4-5@20250929', 'claude-haiku-4-5@20251001',
].map((id) => /** @type {[string, string, Record<string, string>]} */ ([id, id, { 'data-mode': 'full' }]));

const VERTEX_STATIC_MODELS = [
    { group: 'Claude on Vertex AI', options: VERTEX_CLAUDE_MODELS },
    ...GEMINI_SHARED_GROUPS,
    { group: 'Gemini 2.0', options: [['gemini-2.0-flash', 'gemini-2.0-flash (deprecated)'], ['gemini-2.0-flash-001', 'gemini-2.0-flash-001 (deprecated)'], ['gemini-2.0-flash-lite-001', 'gemini-2.0-flash-lite-001 (deprecated)']] },
];

const VERTEX_REGIONS = [
    'global', 'us', 'eu', 'us-central1', 'us-east1', 'us-east4',
    'us-west1', 'us-west2', 'us-west3', 'us-west4',
    'europe-west1', 'europe-west2', 'europe-west3', 'europe-west4', 'europe-west6', 'europe-central2',
    'asia-northeast1', 'asia-northeast3', 'asia-southeast1', 'asia-south1', 'australia-southeast1',
];

const GROQ_STATIC_MODELS = [
    'qwen/qwen3-32b', 'deepseek-r1-distill-llama-70b', 'gemma2-9b-it',
    'meta-llama/llama-4-scout-17b-16e-instruct', 'meta-llama/llama-4-maverick-17b-128e-instruct',
    'llama-3.1-8b-instant', ['llama-3.3-70b-versatile', 'llama-3.3-70b-versatile '],
    'llama-guard-3-8b', 'llama3-70b-8192', 'llama3-8b-8192', 'mistral-saba-24b',
];

const BEDROCK_STATIC_MODELS = [
    {
        group: 'Cross-region inference profiles — US (recommended for Claude 4.x/5.x)',
        options: [
            'us.anthropic.claude-fable-5-2', 'us.anthropic.claude-fable-5-1', 'us.anthropic.claude-sonnet-5', 'us.anthropic.claude-fable-5',
            'us.anthropic.claude-opus-5-5', 'us.anthropic.claude-opus-5', 'us.anthropic.claude-haiku-5-5',
            'us.anthropic.claude-opus-4-8', 'us.anthropic.claude-opus-4-7', 'us.anthropic.claude-opus-4-6-v1',
            'us.anthropic.claude-opus-4-5-20251101-v1:0', 'us.anthropic.claude-opus-4-1-20250805-v1:0', 'us.anthropic.claude-opus-4-20250514-v1:0',
            'us.anthropic.claude-sonnet-4-6', 'us.anthropic.claude-sonnet-4-5-20250929-v1:0', 'us.anthropic.claude-sonnet-4-20250514-v1:0',
            'us.anthropic.claude-haiku-4-5-20251001-v1:0',
        ],
    },
    {
        group: 'Cross-region inference profiles — Global',
        options: [
            'global.anthropic.claude-fable-5-2', 'global.anthropic.claude-fable-5-1', 'global.anthropic.claude-sonnet-5-5',
            'global.anthropic.claude-sonnet-5', 'global.anthropic.claude-fable-5',
            'global.anthropic.claude-opus-5-5', 'global.anthropic.claude-opus-5', 'global.anthropic.claude-haiku-5-5',
            'global.anthropic.claude-opus-4-8', 'global.anthropic.claude-opus-4-7', 'global.anthropic.claude-opus-4-6-v1',
            'global.anthropic.claude-opus-4-5-20251101-v1:0', 'global.anthropic.claude-sonnet-4-6',
            'global.anthropic.claude-sonnet-4-5-20250929-v1:0', 'global.anthropic.claude-haiku-4-5-20251001-v1:0',
        ],
    },
    {
        group: 'Foundation models — Claude 5.x',
        options: ['anthropic.claude-fable-5-1', 'anthropic.claude-sonnet-5', 'anthropic.claude-fable-5', 'anthropic.claude-opus-5'],
    },
    {
        group: 'Foundation models — Claude 3.x (ON_DEMAND)',
        options: [
            'anthropic.claude-3-7-sonnet-20250219-v1:0', 'anthropic.claude-3-5-sonnet-20241022-v2:0',
            'anthropic.claude-3-5-sonnet-20240620-v1:0', 'anthropic.claude-3-5-haiku-20241022-v1:0',
            'anthropic.claude-3-opus-20240229-v1:0', 'anthropic.claude-3-sonnet-20240229-v1:0',
            'anthropic.claude-3-haiku-20240307-v1:0',
        ],
    },
];

const DEEPSEEK_STATIC_MODELS = [
    'deepseek-v4-flash', 'deepseek-v4-flash-vision-exp', 'deepseek-flash',
    'deepseek-v4-pro', 'deepseek-chat', 'deepseek-reasoner', 'deepseek-coder',
];

const PERPLEXITY_STATIC_MODELS = [
    { group: 'Perplexity Sonar Models', options: ['sonar', 'sonar-pro', 'sonar-reasoning', 'sonar-reasoning-pro', 'sonar-deep-research'] },
    { group: 'Offline Models', options: ['r1-1776'] },
    { group: 'Deprecated Models', options: ['llama-3.1-sonar-small-128k-online', 'llama-3.1-sonar-large-128k-online', 'llama-3.1-sonar-huge-128k-online', 'llama-3.1-sonar-small-128k-chat', 'llama-3.1-sonar-large-128k-chat'] },
];

const COHERE_STATIC_MODELS = [
    {
        group: 'Stable',
        options: [
            'c4ai-aya-23-8b', 'c4ai-aya-23', 'c4ai-aya-expanse-8b', 'c4ai-aya-expanse-32b',
            'c4ai-aya-vision-8b', 'c4ai-aya-vision-32b',
            'command-light', 'command', 'command-r', 'command-r-plus',
            'command-r-08-2024', 'command-r-plus-08-2024', 'command-r7b-12-2024',
            'command-a-03-2025', 'command-a-vision-07-2025', 'command-a-plus-05-2026',
        ],
    },
    { group: 'Nightly', options: ['command-light-nightly', 'command-nightly'] },
];

const MOONSHOT_STATIC_MODELS = [
    'kimi-k2.5', 'kimi-k2.6', 'kimi-k2.7-code', 'kimi-k2.7-code-highspeed',
    'kimi-k3', 'kimi-k3.1-pro', 'kimi-k3.1-pro-highspeed',
];

const ZAI_STATIC_MODELS = [
    'glm-5.4', 'glm-5.3', 'glm-5.3-flash', 'glm-5.3-flashx', 'glm-5.3-flashx-legal',
    'glm-5.2', 'glm-5-turbo', 'glm-5v-turbo', 'glm-5.1', 'glm-5',
    'glm-4.7', 'glm-4.7-flash', 'glm-4.7-flashx', 'glm-4.6', 'glm-4.6v', 'glm-4.6v-flash', 'glm-4.6v-flashx',
    'glm-4.5v', 'glm-4.5', 'glm-4.5-air', 'glm-4.5-x', 'glm-4.5-airx', 'glm-4.5-flash',
    'glm-4-32b-0414-128k', 'autoglm-phone-multilingual',
];

function buildVertexAiFormHtml() {
    const expressKey = renderApiKeyBlock({ id: 'api_key_vertexai', label: 'API Key', useLabelTag: true });
    const fullKey = renderApiKeyBlock({
        id: 'vertexai_service_account_json',
        label: 'Service Account JSON Content',
        useLabelTag: true,
        beforeInputHtml: '<div id="vertexai_service_account_status" class="info-block marginTopBot5" style="display: none;"><span id="vertexai_service_account_info"></span></div>',
        warningText: 'For privacy reasons, your Service Account JSON content will be hidden after you click \'Validate JSON\'.',
        extraWarningHtml: '<div class="flex-container"><button type="button" id="vertexai_validate_service_account" class="menu_button menu_button_icon" data-i18n="Validate JSON">Validate JSON</button></div>',
    });
    const regionOpts = renderOptions(VERTEX_REGIONS);
    const modelHtml = renderModelSelectBlock({ id: 'model_vertexai_select', label: 'Google Model', options: VERTEX_STATIC_MODELS });

    return `<div id="vertexai_form" data-source="vertexai"><h4 data-i18n="Google Vertex AI Configuration">Google Vertex AI Configuration</h4><div class="flex-container"><label for="vertexai_auth_mode" data-i18n="Authentication Mode">Authentication Mode:</label><select id="vertexai_auth_mode" class="text_pole"><option value="express" data-i18n="Express Mode (API Key)">Express Mode (API Key)</option><option value="full" data-i18n="Full Version (Service Account)">Full Version (Service Account)</option></select></div><div id="vertexai_express_config" class="vertexai-auth-section" data-mode="express"><h4><span data-i18n="Google Vertex AI Configuration">Google Vertex AI Configuration</span> <a href="https://cloud.google.com/vertex-ai/generative-ai/docs/start/express-mode/overview" data-i18n="(Express mode)" target="_blank" rel="noopener noreferrer">(Express mode)</a></h4><div class="flex-container flexFlowColumn">${expressKey}</div><div class="flex-container flexFlowColumn marginTop10"><label for="vertexai_express_project_id"><span data-i18n="Project ID">Project ID:</span></label><div class="flex-container"><input id="vertexai_express_project_id" name="vertexai_express_project_id" class="text_pole flex1" value="" type="text" autocomplete="off" placeholder="Enter your Project ID"></div><div class="toggle-description justifyLeft marginBot5"><small data-i18n="In Express mode, Region applies only when a Project ID is set. Without one, Google uses the location of your Express mode account. You can find the Project ID in a model 404 error message.">In Express mode, Region applies only when a Project ID is set. Without one, Google uses the location of your Express mode account.<br>You can find the Project ID in a model 404 error message.</small></div></div></div><div id="vertexai_full_config" class="vertexai-auth-section" data-mode="full"><h4><span data-i18n="Service Account Configuration" id="vertexai_full_config_label">Service Account Configuration</span> <a href="https://cloud.google.com/vertex-ai/docs/authentication" target="_blank" rel="noopener noreferrer" id="vertexai_full_config_docs" aria-label="Docs" aria-labelledby="vertexai_full_config_docs vertexai_full_config_label" data-i18n="[aria-label]Docs"><i class="fa-solid fa-circle-question"></i></a></h4><div class="flex-container flexFlowColumn">${fullKey}</div></div><div class="flex-container flexFlowColumn"><label for="vertexai_region"><span data-i18n="Region">Region:</span> <a href="https://cloud.google.com/vertex-ai/generative-ai/docs/learn/locations" target="_blank" rel="noopener noreferrer" title="View available regions and models" data-i18n="[title]View available regions and models" class="notes-link"><span class="fa-solid fa-circle-question note-link-span"></span></a></label><input id="vertexai_region" name="vertexai_region" class="text_pole flex1" value="us-central1" type="text" autocomplete="off" placeholder="e.g., global, us-central1, europe-west1, asia-northeast1" list="vertexai_region_suggestions"><datalist id="vertexai_region_suggestions">${regionOpts}</datalist></div>${modelHtml}</div>`;
}

function buildAwsBedrockFormHtml() {
    const keyHtml = renderApiKeyBlock({
        id: 'api_key_aws_bedrock',
        label: 'AWS Bedrock API Key',
        extraWarningHtml: '<div data-for="api_key_aws_bedrock" class="neutral_warning" data-i18n="Generate a long-term Amazon Bedrock API key from the IAM console (User → Security credentials → API keys for Amazon Bedrock). The key is sent as Authorization: Bearer ...">Generate a long-term Amazon Bedrock API key from the IAM console (User → Security credentials → API keys for Amazon Bedrock). The key is sent as Authorization: Bearer ...</div>',
    });
    const modelHtml = renderModelSelectBlock({
        id: 'model_aws_bedrock_select',
        label: 'Bedrock Model ID',
        wrapDiv: false,
        beforeSelectHtml: '<small class="opacity50p" data-i18n="The list below is a fallback. After Connect succeeds, the live Bedrock catalog for your region replaces these options.">The list below is a fallback. After Connect succeeds, the live Bedrock catalog for your region replaces these options.</small>',
        options: BEDROCK_STATIC_MODELS,
    });
    const customTemplateHtml = '<div class="range-block"><label class="checkbox_label" for="aws_bedrock_use_custom_template"><input id="aws_bedrock_use_custom_template" type="checkbox" aria-describedby="aws_bedrock_use_custom_template_description"><span data-i18n="Use custom invoke template (advanced)">Use custom invoke template (advanced)</span></label><div data-for="aws_bedrock_use_custom_template" class="neutral_warning" data-i18n="Bypasses TauriTavern\'s built-in providers. Use this only when targeting a Bedrock-hosted model we haven\'t wired yet (Titan Text, Writer, Stability, ...)." id="aws_bedrock_use_custom_template_description">Bypasses TauriTavern\'s built-in providers. Use this only when targeting a Bedrock-hosted model we haven\'t wired yet (Titan Text, Writer, Stability, ...).</div></div><div id="aws_bedrock_custom_template_section" class="displayNone"><h4><span data-i18n="Custom invoke body template" id="aws_bedrock_custom_template_label">Custom invoke body template</span></h4><small class="opacity50p" data-i18n="JSON sent to /model/{id}/invoke. Placeholders: {{messages}}, {{system}}, {{model}}, {{max_tokens}}, {{temperature}}.">JSON sent to /model/{id}/invoke. Placeholders: {{messages}}, {{system}}, {{model}}, {{max_tokens}}, {{temperature}}.</small><textarea id="aws_bedrock_custom_template" class="text_pole textarea_compact" rows="6" placeholder="{&quot;messages&quot;:{{messages}},&quot;system&quot;:{{system}},&quot;max_tokens&quot;:{{max_tokens}},&quot;temperature&quot;:{{temperature}}}" aria-labelledby="aws_bedrock_custom_template_label"></textarea><h4><span data-i18n="Response text JSON path" id="aws_bedrock_custom_response_path_label">Response text JSON path</span></h4><small class="opacity50p" data-i18n="Dotted path applied to the non-stream response body (e.g. output.message.content.0.text or generation).">Dotted path applied to the non-stream response body (e.g. <code>output.message.content.0.text</code> or <code>generation</code>).</small><input id="aws_bedrock_custom_response_path" class="text_pole" type="text" autocomplete="off" placeholder="output.message.content.0.text" aria-labelledby="aws_bedrock_custom_response_path_label"><h4><span data-i18n="Stream chunk text JSON path" id="aws_bedrock_custom_stream_path_label">Stream chunk text JSON path</span></h4><small class="opacity50p" data-i18n="Dotted path applied to each streaming chunk JSON (e.g. delta.text or choices.0.delta.content).">Dotted path applied to each streaming chunk JSON (e.g. <code>delta.text</code> or <code>choices.0.delta.content</code>).</small><input id="aws_bedrock_custom_stream_path" class="text_pole" type="text" autocomplete="off" placeholder="delta.text" aria-labelledby="aws_bedrock_custom_stream_path_label"></div>';

    return `<div id="aws_bedrock_form" data-source="aws_bedrock">${keyHtml}<h4><span data-i18n="AWS Region" id="aws_bedrock_region_label">AWS Region</span></h4><input id="aws_bedrock_region" name="aws_bedrock_region" class="text_pole" value="us-east-1" type="text" autocomplete="off" placeholder="us-east-1" aria-labelledby="aws_bedrock_region_label">${modelHtml}${customTemplateHtml}</div>`;
}

function buildCustomFormHtml() {
    const keyHtml = renderApiKeyBlock({ id: 'api_key_custom', label: 'Custom API Key', optionalSmall: true });
    return `<form id="custom_form" data-source="custom"><h4><span data-i18n="Custom Endpoint (Base URL)" id="custom_api_url_text_label">Custom Endpoint (Base URL)</span></h4><div class="flex-container"><input id="custom_api_url_text" class="text_pole wide100p" value="" autocomplete="off" data-i18n="[placeholder]Example: http://localhost:1234/v1" placeholder="Example: http://localhost:1234/v1" aria-labelledby="custom_api_url_text_label"></div><div><small><span data-i18n="Custom endpoint preview">Custom endpoint preview</span><span>:</span> <code id="custom_endpoint_preview"></code><br><span id="custom_endpoint_version_hint"><span data-i18n="Doesn't work? Try adding">Doesn't work? Try adding</span> <code>/v1</code> <span data-i18n="at the end!">at the end!</span> <span data-i18n="completions note prefix"></span><code id="custom_endpoint_preview_suffix"></code> <b data-i18n="suffix will be added automatically.">suffix will be added automatically.</b></span><span id="custom_gemini_endpoint_hint" style="display: none;" data-i18n="custom_gemini_endpoint_hint">Gemini Base URL accepts /v1 or /v1beta; otherwise /v1beta is added. Do not include /models or a generation method.</span></small></div><div id="custom_claude_prompt_caching_section" data-source="custom" data-custom-api-format="claude_messages" style="display: none;"><label class="checkbox_label marginTopBot5" for="custom_claude_prompt_caching"><input id="custom_claude_prompt_caching" type="checkbox" aria-describedby="custom_claude_prompt_caching_description"><span data-i18n="Apply Claude Prompt Caching Strategy">Apply Claude Prompt Caching Strategy</span></label><div class="toggle-description justifyLeft wide100p" id="custom_claude_prompt_caching_description"><span data-i18n="Apply Claude Prompt Caching Strategy Description">Opt in only if this endpoint supports Anthropic Claude prompt caching. TauriTavern will add Claude cache breakpoints and the required caching headers for Custom Claude Messages requests.</span></div></div><div id="custom_openai_responses_websocket_section" data-source="custom" data-custom-api-format="openai_responses" style="display: none;"><label class="checkbox_label marginTopBot5" for="custom_openai_responses_websocket"><input id="custom_openai_responses_websocket" type="checkbox" aria-describedby="custom_openai_responses_websocket_description"><span data-i18n="Enable Responses WebSocket Mode">Enable Responses WebSocket Mode</span></label><div class="toggle-description justifyLeft wide100p" id="custom_openai_responses_websocket_description"><span data-i18n="Enable Responses WebSocket Mode Description">Agent only. Opt in only if this endpoint supports the Responses WebSocket protocol and previous_response_id. TauriTavern will keep a run-scoped connection and send incremental inputs.</span></div></div>${keyHtml}<h4><span data-i18n="Enter a Model ID" id="custom_model_id_label">Enter a Model ID</span></h4><div class="flex-container"><input list="model_custom_select_fill" id="custom_model_id" class="text_pole wide100p" value="" autocomplete="off" data-i18n="[placeholder]Example: gpt-4o" placeholder="Example: gpt-4o" aria-labelledby="custom_model_id_label"><datalist id="model_custom_select_fill" class="text_pole model_custom_select"></datalist></div><h4><span data-i18n="Available Models" id="model_custom_select_label">Available Models</span></h4><div class="flex-container"><select id="model_custom_select" class="text_pole model_custom_select" aria-labelledby="model_custom_select_label"></select></div></form>`;
}

function buildAzureOpenAiFormHtml() {
    const keyHtml = renderApiKeyBlock({ id: 'api_key_azure_openai', name: '', dataKey: 'api_key_azure_openai', dataSetting: 'api_key_azure_openai', label: 'Azure API Key' });
    const modelHtml = renderModelSelectBlock({
        id: 'azure_openai_model',
        label: 'Model Name',
        wrapDiv: false,
        flexSelect: true,
        selectClass: 'text_pole wide100p',
        dataSetting: 'azure_openai_model',
        placeholderText: 'Click \'Connect\' to fetch model name',
        placeholderDisabled: true,
        afterSelectHtml: '<div><small data-i18n="The underlying model of your deployment. This is detected automatically when you connect.">The underlying model of your deployment. This is detected automatically when you connect.</small></div>',
    });
    return `<div id="azure_openai_settings" data-source="azure_openai"><h4><span data-i18n="Azure Base URL" id="azure_base_url_label">Azure Base URL</span></h4><div class="flex-container"><input id="azure_base_url" data-setting="azure_base_url" class="text_pole wide100p" type="text" placeholder="https://your-resource.openai.azure.com/" aria-labelledby="azure_base_url_label"></div><h4><span data-i18n="Deployment Name" id="azure_deployment_name_label">Deployment Name</span></h4><div class="flex-container"><input id="azure_deployment_name" data-setting="azure_deployment_name" class="text_pole wide100p" type="text" placeholder="your-deployment-name" title="The name of your model deployment in Azure." data-i18n="[title]The name of your model deployment in Azure." aria-labelledby="azure_deployment_name_label"></div><h4><span data-i18n="API Version" id="azure_api_version_label">API Version</span></h4><div class="flex-container"><select id="azure_api_version" data-setting="azure_api_version" class="text_pole wide100p" aria-labelledby="azure_api_version_label"><option value="2025-04-01-preview">2025-04-01-preview</option><option value="2024-10-21">2024-10-21</option></select></div>${keyHtml}${modelHtml}</div>`;
}

function buildChatCompletionFormsHtml() {
    const orChat = renderOpenRouterSharedParts('chat');

    /**
     * @param {object} spec
     * @param {string} spec.id
     * @param {string} spec.source
     * @param {'form' | 'div'} [spec.tag]
     * @param {string} [spec.beforeKeyHtml]
     * @param {any} spec.apiKey
     * @param {string} [spec.wrapKeyId]
     * @param {string} [spec.middleHtml]
     * @param {any} spec.modelSelect
     * @param {string} [spec.afterHtml]
     */
    const renderChatForm = (spec) => {
        const tag = spec.tag || 'div';
        const formAttrs = tag === 'form' ? ' action="" method="post" enctype="multipart/form-data" data-tt-no-native-submit' : '';
        const keyHtml = renderApiKeyBlock(spec.apiKey);
        const wrappedKey = spec.wrapKeyId ? `<div id="${esc(spec.wrapKeyId)}">${keyHtml}</div>` : keyHtml;
        return `<${tag} id="${esc(spec.id)}" data-source="${esc(spec.source)}"${formAttrs}>${spec.beforeKeyHtml || ''}${wrappedKey}${spec.middleHtml || ''}${renderModelSelectBlock(spec.modelSelect)}${spec.afterHtml || ''}</${tag}>`;
    };

    const parts = [
        renderChatForm({
            id: 'openai_form',
            source: 'openai',
            tag: 'form',
            apiKey: {
                id: 'api_key_openai',
                label: 'OpenAI API key',
                beforeInputHtml: '<div><a id="openai_api_usage" href="https://platform.openai.com/account/usage" target="_blank"><span data-i18n="View API Usage Metrics">View API Usage Metrics</span></a></div><span><ol><li><span data-i18n="Follow">Follow</span> <a href="https://docs.sillytavern.app/usage/api-connections/openai/" class="notes-link" target="_blank"><span data-i18n="these directions"> these directions </span></a> <span data-i18n="to get your OpenAI API key.">to get your OpenAI API key.</span></li><li><span data-i18n="Enter it in the box below">Enter it in the box below:</span></li></ol></span>',
                afterInputHtml: '<div id="ReverseProxyWarningMessage2" class="reverse_proxy_warning"><b data-i18n="Use Proxy password field instead. This input will be ignored.">Use "Proxy password" field instead. This input will be ignored.</b></div>',
            },
            modelSelect: {
                id: 'model_openai_select',
                label: 'OpenAI Model',
                options: OPENAI_STATIC_MODELS,
                afterSelectHtml: '<label for="openai_bypass_status_check" class="checkbox_label"><input id="openai_bypass_status_check" type="checkbox" /><span data-i18n="Bypass API status check">Bypass API status check</span></label><label for="openai_show_external_models" class="checkbox_label"><input id="openai_show_external_models" type="checkbox" /><span data-i18n="Show External models (provided by API)">Show "External" models (provided by API)</span></label>',
            },
        }),
        renderChatForm({
            id: 'claude_form',
            source: 'claude',
            tag: 'form',
            apiKey: {
                id: 'api_key_claude',
                label: 'Claude API Key',
                beforeInputHtml: '<div><span data-i18n="Get your key from">Get your key from </span><a target="_blank" href="https://console.anthropic.com/account/keys" data-i18n="Anthropic\'s developer console">Anthropic\'s developer console</a>.</div>',
            },
            modelSelect: { id: 'model_claude_select', label: 'Claude Model', options: CLAUDE_STATIC_MODELS },
        }),
        renderChatForm({
            id: 'openrouter_form',
            source: 'openrouter',
            tag: 'form',
            apiKey: {
                id: 'api_key_openrouter',
                label: 'OpenRouter API Key',
                inputClass: 'text_pole flex1 api_key_openrouter',
                beforeInputHtml: orChat.creditsHtml,
            },
            modelSelect: { id: 'model_openrouter_select', label: 'OpenRouter Model' },
            afterHtml: orChat.providersAndQuantHtml,
        }),
        renderChatForm({
            id: 'ai21_form',
            source: 'ai21',
            tag: 'form',
            apiKey: { id: 'api_key_ai21', label: 'AI21 API Key' },
            modelSelect: { id: 'model_ai21_select', label: 'AI21 Model', options: AI21_STATIC_MODELS },
        }),
        renderChatForm({
            id: 'makersuite_form',
            source: 'makersuite',
            tag: 'form',
            apiKey: { id: 'api_key_makersuite', label: 'Google AI Studio API Key' },
            modelSelect: { id: 'model_google_select', label: 'Google Model', options: GOOGLE_STATIC_MODELS },
        }),
        buildVertexAiFormHtml(),
        renderChatForm({
            id: 'mistralai_form',
            source: 'mistralai',
            tag: 'form',
            apiKey: { id: 'api_key_mistralai', label: 'MistralAI API Key' },
            modelSelect: { id: 'model_mistralai_select', label: 'MistralAI Model' },
        }),
        renderChatForm({
            id: 'groq_form',
            source: 'groq',
            apiKey: { id: 'api_key_groq', label: 'Groq API Key' },
            modelSelect: { id: 'model_groq_select', label: 'Groq Model', wrapDiv: false, options: GROQ_STATIC_MODELS },
        }),
        renderChatForm({
            id: 'siliconflow_form',
            source: 'siliconflow',
            apiKey: { id: 'api_key_siliconflow', label: 'SiliconFlow API Key', noLabelI18n: true },
            middleHtml: renderSimpleSelect('siliconflow_endpoint', 'SiliconFlow Endpoint', [
                ['global', 'Global (siliconflow.com)'],
                ['cn', 'China (siliconflow.cn)'],
            ]),
            modelSelect: { id: 'model_siliconflow_select', label: 'SiliconFlow Model', noLabelI18n: true, wrapDiv: false },
        }),
        renderChatForm({
            id: 'minimax_form',
            source: 'minimax',
            apiKey: { id: 'api_key_minimax', label: 'MiniMax API Key' },
            middleHtml: renderSimpleSelect('minimax_endpoint', 'MiniMax Endpoint', [
                ['global', 'Global (minimax.io)'],
                ['cn', 'China (minimaxi.com)'],
            ]),
            modelSelect: { id: 'model_minimax_select', label: 'MiniMax Model', wrapDiv: false, options: ['MiniMax-M4', 'MiniMax-M4-Highspeed', 'MiniMax-M3.1-Flash', 'MiniMax-M3'] },
        }),
        buildAwsBedrockFormHtml(),
        renderChatForm({
            id: 'electronhub_form',
            source: 'electronhub',
            apiKey: {
                id: 'api_key_electronhub',
                label: 'Electron Hub API Key',
                beforeInputHtml: '<div><a href="https://playground.electronhub.ai/console" target="_blank" data-i18n="View Remaining Credits">View Remaining Credits</a></div>',
            },
            modelSelect: { id: 'model_electronhub_select', label: 'Electron Hub Model' },
        }),
        renderChatForm({
            id: 'chutes_form',
            source: 'chutes',
            apiKey: {
                id: 'api_key_chutes',
                label: 'Chutes API Key',
                beforeInputHtml: '<div id="chutes_credits_display"><a href="https://chutes.ai/app/api/billing-balance" target="_blank" data-i18n="View Billing/Balance">View Billing/Balance</a></div>',
            },
            modelSelect: { id: 'model_chutes_select', label: 'Chutes Model' },
        }),
        renderChatForm({
            id: 'nanogpt_form',
            source: 'nanogpt',
            apiKey: {
                id: 'api_key_nanogpt',
                label: 'NanoGPT API Key',
                beforeInputHtml: '<a href="https://nano-gpt.com/balance" target="_blank" rel="noopener noreferrer" class="nanogpt_view_credits" data-i18n="View Remaining Credits">View Remaining Credits</a><span class="nanogpt_credits_display marginLeft5"></span>',
            },
            modelSelect: { id: 'model_nanogpt_select', label: 'NanoGPT Model' },
            afterHtml: '<div><h4><span data-i18n="Model Providers" id="nanogpt_provider_label">Model Providers</span> <i id="nanogpt_provider_warning" class="fa-solid fa-circle-exclamation displayNone" title="Deselect inapplicable provider(s) or select an applicable provider to avoid a 404 error."></i></h4><select id="nanogpt_provider" aria-labelledby="nanogpt_provider_label"><option value="" data-i18n="Auto">Auto</option></select><label class="checkbox_label marginTopBot5" for="nanogpt_payg_override" data-i18n="[title]Force NanoGPT pay-as-you-go billing for this request." title="Force NanoGPT pay-as-you-go billing for this request."><input id="nanogpt_payg_override" type="checkbox" title="Force NanoGPT pay-as-you-go billing for this request." data-i18n="[title]Force NanoGPT pay-as-you-go billing for this request."><span data-i18n="Use pay-as-you-go billing">Use pay-as-you-go billing</span></label></div>',
        }),
        renderChatForm({
            id: 'workers_ai_form',
            source: 'workers_ai',
            apiKey: {
                id: 'api_key_workers_ai',
                label: 'Cloudflare Workers AI API Key',
                labelHref: 'https://dash.cloudflare.com/?to=/:account/ai/workers-ai/api-quick-start',
            },
            middleHtml: '<h4><a href="https://dash.cloudflare.com/?to=/:account/workers-and-pages" target="_blank" rel="noopener noreferrer"><span id="workers_ai_account_id_label" data-i18n="Cloudflare Account ID">Cloudflare Account ID</span></a></h4><div class="flex-container"><input id="workers_ai_account_id" class="text_pole flex1" value="" type="text" autocomplete="off" placeholder="e.g. 023e105f4ecef8ad9ca31a8372d0c353" data-i18n="[placeholder]e.g. 023e105f4ecef8ad9ca31a8372d0c353" aria-labelledby="workers_ai_account_id_label"></div>',
            modelSelect: { id: 'model_workers_ai_select', label: 'Workers AI Model' },
        }),
        renderChatForm({
            id: 'deepseek_form',
            source: 'deepseek',
            apiKey: { id: 'api_key_deepseek', label: 'DeepSeek API Key' },
            modelSelect: { id: 'model_deepseek_select', label: 'DeepSeek Model', options: DEEPSEEK_STATIC_MODELS },
        }),
        renderChatForm({
            id: 'opencode_form',
            source: 'opencode',
            apiKey: { id: 'api_key_opencode', label: 'OpenCode API Key', noLabelI18n: true, labelHref: 'https://opencode.ai/docs/zen/' },
            middleHtml: renderSimpleSelect('opencode_endpoint', 'OpenCode Service', [['zen', 'Zen', true], ['go', 'Go', true]], true)
                + renderSimpleSelect('opencode_api_format', 'API Format', [
                    ['openai_compat', 'OpenAI Chat Completions', true],
                    ['openai_responses', 'OpenAI Responses', true],
                    ['claude_messages', 'Claude Messages', true],
                    ['gemini', 'Gemini generateContent', true],
                ], true),
            modelSelect: { id: 'model_opencode_select', label: 'OpenCode Model', noLabelI18n: true, wrapDiv: false },
        }),
        renderChatForm({
            id: 'fireworks_form',
            source: 'fireworks',
            apiKey: { id: 'api_key_fireworks', label: 'Fireworks AI API Key' },
            modelSelect: { id: 'model_fireworks_select', label: 'Fireworks AI Model' },
        }),
        renderChatForm({
            id: 'cometapi_form',
            source: 'cometapi',
            apiKey: { id: 'api_key_cometapi', label: 'CometAPI API Key', labelHref: 'https://api.cometapi.com/' },
            modelSelect: { id: 'model_cometapi_select', label: 'CometAPI Model', flexSelect: true, selectClass: 'flex1' },
        }),
        renderChatForm({
            id: 'perplexity_form',
            source: 'perplexity',
            apiKey: { id: 'api_key_perplexity', label: 'Perplexity API Key' },
            modelSelect: { id: 'model_perplexity_select', label: 'Perplexity Model', wrapDiv: false, options: PERPLEXITY_STATIC_MODELS },
        }),
        renderChatForm({
            id: 'cohere_form',
            source: 'cohere',
            tag: 'form',
            apiKey: { id: 'api_key_cohere', label: 'Cohere API Key' },
            modelSelect: { id: 'model_cohere_select', label: 'Cohere Model', options: COHERE_STATIC_MODELS },
        }),
        buildCustomFormHtml(),
        renderChatForm({
            id: 'xai_form',
            source: 'xai',
            apiKey: { id: 'api_key_xai', label: 'xAI API Key', labelHref: 'https://console.x.ai/' },
            modelSelect: { id: 'model_xai_select', label: 'xAI Model' },
        }),
        renderChatForm({
            id: 'aimlapi_form',
            source: 'aimlapi',
            apiKey: { id: 'api_key_aimlapi', label: 'AI/ML API Key' },
            modelSelect: { id: 'model_aimlapi_select', label: 'AI/ML Model', wrapDiv: false, emptySelect: true },
        }),
        renderChatForm({
            id: 'pollinations_form',
            source: 'pollinations',
            beforeKeyHtml: renderSimpleSelect('pollinations_endpoint', 'Pollinations Endpoint', [
                ['anonymous', 'Anonymous (No Key)'],
                ['authenticated', 'Authenticated (API Key)'],
            ]),
            wrapKeyId: 'pollinations_key_section',
            apiKey: { id: 'api_key_pollinations', label: 'Pollinations API Key', labelHref: 'https://enter.pollinations.ai/' },
            modelSelect: { id: 'model_pollinations_select', label: 'Pollinations Model', wrapDiv: false, emptySelect: true },
        }),
        renderChatForm({
            id: 'moonshot_form',
            source: 'moonshot',
            apiKey: { id: 'api_key_moonshot', label: 'Moonshot AI API Key', labelHref: 'https://platform.moonshot.ai/console/api-keys' },
            middleHtml: renderSimpleSelect('moonshot_endpoint', 'Moonshot Endpoint', [
                ['global', 'Global (moonshot.ai)'],
                ['cn', 'China (moonshot.cn)'],
            ]),
            modelSelect: { id: 'model_moonshot_select', label: 'Moonshot AI Model', wrapDiv: false, options: MOONSHOT_STATIC_MODELS },
        }),
        renderChatForm({
            id: 'zai_form',
            source: 'zai',
            apiKey: { id: 'api_key_zai', label: 'Z.AI API Key', labelHref: 'https://z.ai/manage-apikey/apikey-list' },
            middleHtml: renderSimpleSelect('zai_endpoint', 'Z.AI Endpoint', [
                ['common', 'Common API'],
                ['coding', 'Coding API'],
            ]),
            modelSelect: { id: 'model_zai_select', label: 'Z.AI Model', wrapDiv: false, options: ZAI_STATIC_MODELS },
        }),
        buildAzureOpenAiFormHtml(),
    ];

    return parts.join('');
}

/**
 * Synchronously expands declarative API provider form slots inside the rm_api_block fragment
 * before localization and drawer-hydrated listeners run.
 * @param {DocumentFragment | HTMLElement} root
 */
export function renderApiFormsInFragment(root) {
    const slotRenderers = {
        textgen: buildTextGenFormsHtml,
        chat: buildChatCompletionFormsHtml,
    };
    for (const [slotName, buildHtml] of Object.entries(slotRenderers)) {
        const slot = root.querySelector(`[data-api-forms-slot="${slotName}"]`);
        if (!slot) {
            continue;
        }
        const tpl = document.createElement('template');
        tpl.innerHTML = buildHtml();
        slot.replaceWith(document.importNode(tpl.content, true));
    }
}
