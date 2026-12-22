import { afterAll, expect, test } from '@rstest/core';
import { computeAccessibleName } from 'dom-accessibility-api';
import { createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost, close } = await createFrontend();
await startHost();
await load('script.js');
const $ = window.jQuery;
const script = (await load('script.js'));
const { ensureDrawerHydrated } = await load('tauri/main/services/drawer-runtime/drawer-hydrator.js');
await Promise.all([ensureDrawerHydrated('left-nav-panel'), ensureDrawerHydrated('rm_api_block')]);
const hostAvailability = await load('tauri/main/adapters/st/host-availability.js');
hostAvailability.chatCompletionSources.install('all');

test('Select2 keeps the field name and accepts native, generic and jQuery activation', () => {
    const source = $('#model_openrouter_select').empty().append('<option value="a">A</option><option value="b">B</option>');
    const name = computeAccessibleName(source[0], { hidden: true });
    source.select2();
    const trigger = source.next().find('.select2-selection')[0];
    expect(name && computeAccessibleName(trigger, { hidden: true }).includes(name)).toBeTruthy();
    for (const click of [element => element.click(), element => element.dispatchEvent(new window.Event('click', { bubbles: true })), element => $(element).trigger('click')]) {
        source.val('a').trigger('change');
        click(trigger);
        expect(source.data('select2').isOpen()).toBe(true);
        click($('.select2-results__option').filter((_, item) => item.textContent === 'B')[0]);
        expect(source.val()).toBe('b');
    }
    source.select2('destroy');
});

test('a saved key rejects on refresh failure and clears the input to avoid a duplicate write', async () => {
    const secrets = (await load('scripts/secrets.js'));
    $('#api_key_openai').val('TEST-ONLY');
    const previousInvoke = window.__TAURI_INTERNALS__.invoke;
    const seenActions = [];
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'secret_handle') {
            const action = args?.request?.action;
            seenActions.push(action);
            if (action === 'write') return 'saved';
            expect(action).toBe('read_state');
            throw { InternalServerError: 'Test refresh failure' };
        }
        return previousInvoke(command, args, options);
    };
    window.__TAURITAVERN__?.invoke?.invalidateAll?.('secret_handle');
    try {
        await expect(secrets.writeSecret('api_key_openai', 'TEST-ONLY', 'Test key')).rejects.toThrow(/refresh API key state/);
        expect(seenActions).toEqual(['write', 'read_state']);
        expect($('#api_key_openai').val()).toBe('');
    } finally {
        window.__TAURI_INTERNALS__.invoke = previousInvoke;
        window.__TAURITAVERN__?.invoke?.invalidateAll?.('secret_handle');
    }
});

test('Connection Manager restricts requests to Chat Completion and ignores legacy text completion profiles', async () => {
    const { CONNECT_API_MAP, initDefaultSlashCommands } = (await load('scripts/slash-commands.js'));
    if (Object.keys(CONNECT_API_MAP).length === 0) {
        initDefaultSlashCommands();
    }
    const { ConnectionManagerRequestService } = (await load('scripts/extensions/shared.js'));
    const { extension_settings } = (await load('scripts/extensions.js'));
    const previousInvoke = window.__TAURI_INTERNALS__.invoke;
    const previousProfiles = extension_settings.connectionManager.profiles;
    let seenCommand;
    let seenBody;

    try {
        const legacyTcProfile = { id: 'cm-tc', name: 'CM TC', mode: 'tc', api: 'koboldcpp', 'api-url': 'http://127.0.0.1:5001' };
        const ccProfile = { id: 'cm-cc', name: 'CM CC', mode: 'cc', api: 'openai', model: 'gpt-4o' };
        extension_settings.connectionManager.profiles = [legacyTcProfile, ccProfile];

        expect(ConnectionManagerRequestService.getAllowedTypes()).toEqual({ openai: 'Chat Completion' });
        expect(ConnectionManagerRequestService.isProfileSupported(legacyTcProfile)).toBe(false);
        expect(ConnectionManagerRequestService.isProfileSupported(ccProfile)).toBe(true);
        expect(ConnectionManagerRequestService.getSupportedProfiles().map(profile => profile.id)).toEqual(['cm-cc']);
        expect(() => ConnectionManagerRequestService.validateProfile(legacyTcProfile)).toThrow();

        window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
            if (command === 'generate_chat_completion') {
                seenCommand = command;
                seenBody = args?.dto;
                throw { Unauthorized: 'Invalid API key' };
            }
            return previousInvoke(command, args, options);
        };

        let thrown;
        try {
            await ConnectionManagerRequestService.sendRequest('cm-cc', [{ role: 'user', content: 'Hi' }], 16, { includePreset: false });
        } catch (error) {
            thrown = error;
        }
        expect(seenCommand).toBe('generate_chat_completion');
        expect(seenBody?.model).toBe('gpt-4o');
        expect(thrown?.cause?.message).toMatch(/Invalid API key/);
    } finally {
        window.__TAURI_INTERNALS__.invoke = previousInvoke;
        extension_settings.connectionManager.profiles = previousProfiles;
    }
});

afterAll(() => {
    script.cancelPendingSettingsSave();
    close();
});
