import { afterAll, expect, onTestFinished, test } from '@rstest/core';
import { captureBrowserErrors, createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost, initializeChatRendering, close } = await createFrontend();
const handles = new Map();
let nextRid = 1;
const hostInvoke = window.__TAURI_INTERNALS__.invoke;
window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
    if (command === 'open_chat_payload_jsonl') {
        const rid = nextRid++;
        handles.set(rid, new window.TextEncoder().encode(`${JSON.stringify({ chat_metadata: { integrity: 'grp-int' } })}\n`));
        return { readerId: rid, revision: 1 };
    }
    if (command === 'read_bytes') {
        const buf = handles.get(args.rid) ?? new window.Uint8Array(0);
        handles.set(args.rid, new window.Uint8Array(0));
        return buf;
    }
    if (command === 'plugin:resources|close') {
        handles.delete(args.rid);
        return;
    }
    if (command === 'group_handle' && args?.request?.action === 'update') {
        return { ok: true };
    }
    return hostInvoke(command, args, options);
};
await startHost();

const main = await initializeChatRendering();
const tagsModule = await load('scripts/tags.js');
const filtersModule = await load('scripts/filters.js');
const groupChats = await load('scripts/group-chats.js');
const powerUserModule = await load('scripts/power-user.js');
const { initializeListThumbnails } = await load('scripts/tauri/list-thumbnails.js');
const { accountStorage } = await load('scripts/util/AccountStorage.js');
initializeListThumbnails({ avatar_persona_original_images_enabled: false });

const { FILTER_STATES, FILTER_TYPES } = filtersModule;
const {
    TAG_FOLDER_DEFAULT_TYPE,
    applyTagsOnGroupSelect,
    filterByTagState,
    loadTagsSettings,
    printTagFilters,
    tag_filter_type,
} = tagsModule;
const { power_user } = powerUserModule;

afterAll(() => close());

function makeCharacter(name, extra = {}) {
    return {
        name,
        avatar: `${name}.png`,
        chat: `${name}-chat`,
        shallow: false,
        fav: false,
        description: '',
        personality: '',
        first_mes: '',
        scenario: '',
        mes_example: '',
        creatorcomment: '',
        create_date: '2026-01-01T12:00:00Z',
        json_data: '',
        data: { extensions: {}, tags: [], creator_notes: '', creator: '' },
        ...extra,
    };
}

function resetFilters() {
    for (const helper of [main.entitiesFilter, groupChats.groupCandidatesFilter, groupChats.groupMembersFilter]) {
        helper.setFilterData(FILTER_TYPES.TAG, { selected: [], excluded: [] }, true);
        helper.setFilterData(FILTER_TYPES.SEARCH, '', true);
        helper.setFilterData(FILTER_TYPES.FOLDER, FILTER_STATES.UNDEFINED, true);
        helper.setFilterData(FILTER_TYPES.FAV, FILTER_STATES.UNDEFINED, true);
        helper.setFilterData(FILTER_TYPES.GROUP, FILTER_STATES.UNDEFINED, true);
    }
}

test('tag filter shared refresh matches standalone rendering, tracks group inactive tags, preserves staged create tags, and cleans missing filters', async () => {
    resetFilters();
    power_user.bogus_folders = true;
    power_user.show_tag_filters = true;
    power_user.show_tag_filters_group_candidates = true;
    power_user.show_tag_filters_group_members = true;

    const alice = makeCharacter('Alice');
    const bob = makeCharacter('Bob');
    const carol = makeCharacter('Carol');
    main.characters.splice(0, main.characters.length, alice, bob, carol);

    const group = {
        id: 'grp-1',
        name: 'Party',
        chat_id: 'grp-chat',
        chats: ['grp-chat'],
        members: ['Alice.png'],
        disabled_members: [],
    };
    groupChats.applyGroupsSnapshot([group]);
    await groupChats.openGroupById('grp-1', { chatId: 'grp-chat' });
    main.setMenuType('group_edit');

    const tagShared = { id: 't-shared', name: 'Shared', folder_type: 'OPEN', sort_order: 1, color: '', color2: '' };
    const tagMemberOnly = { id: 't-member', name: 'MemberOnly', folder_type: TAG_FOLDER_DEFAULT_TYPE, sort_order: 2, color: '', color2: '' };
    const tagCandidateOnly = { id: 't-cand', name: 'CandidateOnly', folder_type: TAG_FOLDER_DEFAULT_TYPE, sort_order: 3, color: '', color2: '' };
    const tagUnassigned = { id: 't-unassigned', name: 'Unassigned', folder_type: TAG_FOLDER_DEFAULT_TYPE, sort_order: 4, color: '', color2: '' };

    loadTagsSettings({
        tags: [tagCandidateOnly, tagUnassigned, tagShared, tagMemberOnly],
        tag_map: {
            'Alice.png': ['t-shared', 't-member'],
            'Bob.png': ['t-shared', 't-cand'],
            'Carol.png': [],
            'grp-1': ['t-shared'],
        },
    });

    // Seed stale filters (one deleted tag, one unassigned tag) plus a valid selected open folder.
    main.entitiesFilter.setFilterData(FILTER_TYPES.TAG, {
        selected: ['t-shared', 't-deleted'],
        excluded: ['t-unassigned'],
    }, true);
    groupChats.groupMembersFilter.setFilterData(FILTER_TYPES.TAG, {
        selected: ['t-unassigned'],
        excluded: [],
    }, true);
    accountStorage.setItem('CharacterList_tag_t-deleted', 'SELECTED');
    accountStorage.setItem('CharacterList_tag_t-unassigned', 'EXCLUDED');
    accountStorage.setItem('GroupMembers_tag_t-unassigned', 'SELECTED');

    const charFilterEl = window.document.querySelector('#rm_characters_block .rm_tag_filter');
    const membersFilterEl = window.document.querySelector('.rm_group_members_header ~ .rm_tag_controls .rm_tag_filter');
    const candidatesFilterEl = window.document.querySelector('#rm_group_add_members_header ~ .rm_tag_controls .rm_tag_filter');

    // Count full list wipes on the group filter containers during printCharacters:
    // each group filter container must be rebuilt once, not twice via nested applyTagsOnGroupSelect.
    let membersEmptyCount = 0;
    let candidatesEmptyCount = 0;
    const observer = new window.MutationObserver(records => {
        for (const record of records) {
            if (record.removedNodes.length > 0 && record.addedNodes.length === 0) {
                if (record.target === membersFilterEl) membersEmptyCount += 1;
                if (record.target === candidatesFilterEl) candidatesEmptyCount += 1;
            }
        }
    });
    // Pre-populate once so the next printCharacters produces observable removals.
    printTagFilters(tag_filter_type.group_members_list);
    printTagFilters(tag_filter_type.group_candidates_list);

    // Re-seed stale filters after priming to verify printCharacters cleans them cleanly.
    main.entitiesFilter.setFilterData(FILTER_TYPES.TAG, {
        selected: ['t-shared', 't-deleted'],
        excluded: ['t-unassigned'],
    }, true);
    groupChats.groupMembersFilter.setFilterData(FILTER_TYPES.TAG, {
        selected: ['t-unassigned'],
        excluded: [],
    }, true);
    accountStorage.setItem('CharacterList_tag_t-deleted', 'SELECTED');
    accountStorage.setItem('CharacterList_tag_t-unassigned', 'EXCLUDED');
    accountStorage.setItem('GroupMembers_tag_t-unassigned', 'SELECTED');

    // Make the character list panel visible so tag controls are genuinely focusable in the browser.
    window.$('#right-nav-panel').removeClass('closedDrawer').addClass('openDrawer').show();
    window.$('#rm_characters_block').show();

    // Place focus on a tag inside character filter controls to confirm keepFocus preserves it.
    printTagFilters(tag_filter_type.character);
    const focusBefore = charFilterEl.querySelector('.tag[id="t-member"]');
    focusBefore.focus();
    expect(window.document.activeElement).toBe(focusBefore);

    observer.observe(membersFilterEl, { childList: true });
    observer.observe(candidatesFilterEl, { childList: true });
    try {
        await main.printCharacters();
    } finally {
        observer.disconnect();
    }

    // 1. Each group filter container was emptied once (no redundant nested redraw from applyTagsOnGroupSelect).
    expect(membersEmptyCount).toBe(1);
    expect(candidatesEmptyCount).toBe(1);

    // 2. Missing & unassigned tag filters cleaned from helpers and accountStorage.
    expect(main.entitiesFilter.getFilterData(FILTER_TYPES.TAG)).toEqual({
        selected: ['t-shared'],
        excluded: [],
    });
    expect(groupChats.groupMembersFilter.getFilterData(FILTER_TYPES.TAG)).toEqual({
        selected: [],
        excluded: [],
    });
    expect(accountStorage.getItem('CharacterList_tag_t-deleted')).toBeNull();
    expect(accountStorage.getItem('CharacterList_tag_t-unassigned')).toBeNull();
    expect(accountStorage.getItem('GroupMembers_tag_t-unassigned')).toBeNull();

    // 3. Character filter list order, ARIA controls relation, focus retention, and bogus drilldown.
    const filterTagIds = el => Array.from(el.querySelectorAll('.tag:not(.actionable)')).map(node => node.id);
    const absentTagIds = el => Array.from(el.querySelectorAll('.tag.tag-absent')).map(node => node.id);

    expect(filterTagIds(charFilterEl)).toEqual(['t-shared', 't-member', 't-cand']);
    expect(window.document.activeElement?.id).toBe('t-member');
    const showTagListBtn = charFilterEl.closest('.rm_tag_controls').querySelector('.showTagList');
    expect(showTagListBtn.getAttribute('aria-controls')).toBe(charFilterEl.id);
    const drilldownIds = Array.from(
        window.document.querySelectorAll('#rm_characters_block .rm_tag_bogus_drilldown .tag'),
    ).map(node => node.id);
    expect(drilldownIds).toEqual(['t-shared']);

    // 4. Group members vs group candidates inactive tags:
    // Alice (member) has t-shared, t-member -> t-cand is absent in members list.
    // Bob (candidate) has t-shared, t-cand -> t-member is absent in candidates list.
    expect(filterTagIds(membersFilterEl)).toEqual(['t-shared', 't-member', 't-cand']);
    expect(absentTagIds(membersFilterEl)).toEqual(['t-cand']);
    expect(filterTagIds(candidatesFilterEl)).toEqual(['t-shared', 't-member', 't-cand']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-member']);

    // 5. Standalone printTagFilters matches batch output identically.
    printTagFilters(tag_filter_type.group_members_list);
    printTagFilters(tag_filter_type.group_candidates_list);
    expect(filterTagIds(membersFilterEl)).toEqual(['t-shared', 't-member', 't-cand']);
    expect(absentTagIds(membersFilterEl)).toEqual(['t-cand']);
    expect(filterTagIds(candidatesFilterEl)).toEqual(['t-shared', 't-member', 't-cand']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-member']);

    // 6. Empty group context clears displayed regular filter tags while keeping actionable buttons.
    groupChats.resetSelectedGroup();
    printTagFilters(tag_filter_type.group_members_list);
    expect(filterTagIds(membersFilterEl)).toEqual([]);
    expect(membersFilterEl.querySelectorAll('.tag.actionable').length).toBeGreaterThan(0);

    // 7. group_create staged tags in #groupTagList are preserved across printCharacters / applyTagsOnGroupSelect.
    main.setMenuType('group_create');
    const groupTagList = window.document.getElementById('groupTagList');
    groupTagList.innerHTML = '<span class="tag" id="t-member"></span>';
    await main.printCharacters();
    expect(Array.from(groupTagList.querySelectorAll('.tag')).map(n => n.id)).toEqual(['t-member']);
    applyTagsOnGroupSelect();
    expect(Array.from(groupTagList.querySelectorAll('.tag')).map(n => n.id)).toEqual(['t-member']);
});

test('folder mode single-pass scan preserves OPEN + overlapping CLOSED folders, hidden counts, filters, and standalone filterByTagState parity', () => {
    resetFilters();
    power_user.bogus_folders = true;
    power_user.fuzzy_search = false;
    power_user.sort_field = 'name';
    power_user.sort_order = 'asc';
    power_user.sort_rule = null;
    window.$('#character_sort_order option[data-field="name"][data-order="asc"]').prop('selected', true);

    const openOnly = makeCharacter('Alpha');
    const openAndClosedA = makeCharacter('Beta');
    const openAndBothClosed = makeCharacter('Gamma');
    const closedOnlyB = makeCharacter('Delta');
    const untagged = makeCharacter('Epsilon');
    main.characters.splice(0, main.characters.length, openOnly, openAndClosedA, openAndBothClosed, closedOnlyB, untagged);

    const openGroup = {
        id: 'grp-open',
        name: 'ZetaGroup',
        chat_id: 'grp-open-chat',
        chats: ['grp-open-chat'],
        members: [],
        disabled_members: [],
    };
    groupChats.applyGroupsSnapshot([openGroup]);

    const fOpen = { id: 'f-open', name: 'OpenFolder', folder_type: 'OPEN', sort_order: 1, color: '', color2: '' };
    const fClosedA = { id: 'f-closed-a', name: 'ClosedA', folder_type: 'CLOSED', sort_order: 2, color: '', color2: '' };
    const fClosedB = { id: 'f-closed-b', name: 'ClosedB', folder_type: 'CLOSED', sort_order: 3, color: '', color2: '' };
    const fEmpty = { id: 'f-empty', name: 'EmptyMatch', folder_type: 'OPEN', sort_order: 4, color: '', color2: '' };
    const tExclude = { id: 't-exclude', name: 'ExcludeMe', folder_type: TAG_FOLDER_DEFAULT_TYPE, sort_order: 5, color: '', color2: '' };

    loadTagsSettings({
        tags: [fOpen, fClosedA, fClosedB, fEmpty, tExclude],
        tag_map: {
            'Alpha.png': ['f-open', 'f-open'], // duplicate tag ID must not double-count
            'Beta.png': ['f-open', 'f-closed-a'],
            'Gamma.png': ['f-open', 'f-closed-a', 'f-closed-b', 't-exclude'],
            'Delta.png': ['f-closed-b'],
            'Epsilon.png': [],
            'grp-open': ['f-open'],
        },
    });

    // 1. Default unfiltered view:
    // Top level hides Beta, Gamma, Delta (all in at least one active CLOSED folder) and hides EmptyMatch (0 sub entities).
    const base = main.getEntitiesList({ doFilter: true });
    const byId = list => new Map(list.map(e => [`${e.type}:${e.id}`, e]));
    const baseMap = byId(base);

    expect(base.filter(e => e.type !== 'tag').map(e => e.item.name)).toEqual(['Alpha', 'Epsilon', 'ZetaGroup']);
    expect(base.filter(e => e.type === 'tag').map(e => e.id)).toEqual(['f-open', 'f-closed-a', 'f-closed-b']);

    // OPEN folder has 4 raw members (Alpha, Beta, Gamma, ZetaGroup), 2 visible (Alpha, ZetaGroup), 2 hidden (Beta, Gamma).
    expect(baseMap.get('tag:f-open').entities.map(e => e.item.name)).toEqual(['Alpha', 'ZetaGroup']);
    expect(baseMap.get('tag:f-open').hidden).toBe(2);

    // CLOSED folders show their own members even when overlapping another CLOSED folder!
    expect(baseMap.get('tag:f-closed-a').entities.map(e => e.item.name)).toEqual(['Beta', 'Gamma']);
    expect(baseMap.get('tag:f-closed-a').hidden).toBe(0);
    expect(baseMap.get('tag:f-closed-b').entities.map(e => e.item.name)).toEqual(['Delta', 'Gamma']);
    expect(baseMap.get('tag:f-closed-b').hidden).toBe(0);

    // Standalone filterByTagState parity check on raw entities.
    const rawEntities = [
        ...main.characters.map((item, idx) => main.characterToEntity(item, idx)),
        main.groupToEntity(openGroup),
        ...[fOpen, fClosedA, fClosedB, fEmpty].map(t => main.tagToEntity(t)),
    ];
    const openSubUnhidden = filterByTagState(rawEntities, { subForEntity: main.tagToEntity(fOpen), filterHidden: false });
    const openSubVisible = filterByTagState(rawEntities, { subForEntity: main.tagToEntity(fOpen), filterHidden: true });
    const closedASubVisible = filterByTagState(rawEntities, { subForEntity: main.tagToEntity(fClosedA), filterHidden: true });
    expect(openSubUnhidden.map(e => e.item.name)).toEqual(['Alpha', 'Beta', 'Gamma', 'ZetaGroup']);
    expect(openSubVisible.map(e => e.item.name)).toEqual(['Alpha', 'ZetaGroup']);
    expect(closedASubVisible.map(e => e.item.name)).toEqual(['Beta', 'Gamma']);

    // 2. Selecting ClosedA (drilling into ClosedA):
    // ClosedA is removed as a folder; Beta becomes visible (only in ClosedA),
    // while Gamma stays hidden because it also belongs to still-closed ClosedB!
    main.entitiesFilter.setFilterData(FILTER_TYPES.TAG, { selected: ['f-closed-a'], excluded: [] }, true);
    const drilledA = main.getEntitiesList({ doFilter: true });
    const drilledAMap = byId(drilledA);
    expect(drilledA.filter(e => e.type !== 'tag').map(e => e.item.name)).toEqual(['Beta']);
    expect(drilledA.filter(e => e.type === 'tag').map(e => e.id)).toEqual(['f-open', 'f-closed-b']);
    expect(drilledAMap.get('tag:f-open').entities.map(e => e.item.name)).toEqual(['Beta']);
    expect(drilledAMap.get('tag:f-open').hidden).toBe(3); // 4 raw in f-open minus 1 visible (Beta)
    expect(drilledAMap.get('tag:f-closed-b').entities.map(e => e.item.name)).toEqual(['Gamma']);

    // 3. Selecting BOTH ClosedA and ClosedB unlocks Gamma!
    main.entitiesFilter.setFilterData(FILTER_TYPES.TAG, { selected: ['f-closed-a', 'f-closed-b'], excluded: [] }, true);
    const drilledBoth = main.getEntitiesList({ doFilter: true });
    expect(drilledBoth.filter(e => e.type !== 'tag').map(e => e.item.name)).toEqual(['Gamma']);
    expect(drilledBoth.filter(e => e.type === 'tag').map(e => e.id)).toEqual(['f-open']);
    expect(byId(drilledBoth).get('tag:f-open').entities.map(e => e.item.name)).toEqual(['Gamma']);

    // 4. Excluding a tag removes excluded members & folders and reflects in hidden count.
    main.entitiesFilter.setFilterData(FILTER_TYPES.TAG, { selected: [], excluded: ['f-closed-b', 't-exclude'] }, true);
    const excludedList = main.getEntitiesList({ doFilter: true });
    expect(excludedList.filter(e => e.type === 'tag').map(e => e.id)).toEqual(['f-open', 'f-closed-a']);
    // Gamma is excluded by t-exclude; Delta is excluded by f-closed-b.
    expect(byId(excludedList).get('tag:f-closed-a').entities.map(e => e.item.name)).toEqual(['Beta']);
    expect(byId(excludedList).get('tag:f-closed-a').hidden).toBe(1);

    // 5. "Show only folders" keeps folders with populated character lists, and falls back to characters when no folders match.
    resetFilters();
    main.entitiesFilter.setFilterData(FILTER_TYPES.FOLDER, FILTER_STATES.SELECTED, true);
    const onlyFolders = main.getEntitiesList({ doFilter: true });
    expect(onlyFolders.every(e => e.type === 'tag')).toBe(true);
    expect(byId(onlyFolders).get('tag:f-open').entities.map(e => e.item.name)).toEqual(['Alpha', 'ZetaGroup']);

    main.entitiesFilter.setFilterData(FILTER_TYPES.SEARCH, 'Epsilon', true);
    const fallbackChars = main.getEntitiesList({ doFilter: true });
    expect(fallbackChars.map(e => `${e.type}:${e.item.name}`)).toEqual(['character:Epsilon']);

    // 6. Search term surfaces matching empty folders.
    resetFilters();
    main.entitiesFilter.setFilterData(FILTER_TYPES.SEARCH, 'EmptyMatch', true);
    const emptySearch = main.getEntitiesList({ doFilter: true });
    expect(emptySearch.map(e => `${e.type}:${e.id}`)).toEqual(['tag:f-empty']);
    expect(emptySearch[0].entities).toEqual([]);
    expect(emptySearch[0].hidden).toBe(0);
});

test('group editor tag filters use active editor members across group create, background selected_group, and existing openGroupId', async () => {
    const app = await createFrontend();
    onTestFinished(app.close);
    const { errors, failed } = captureBrowserErrors(app.window);

    const groupHandles = new Map();
    let nextGroupRid = 1000;
    const baseInvoke = app.window.__TAURI_INTERNALS__.invoke;
    app.window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'open_chat_payload_jsonl' && args?.target?.kind === 'group') {
            const rid = nextGroupRid++;
            groupHandles.set(rid, new app.window.TextEncoder().encode(`${JSON.stringify({ chat_metadata: { integrity: 'grp-int' } })}\n`));
            return { readerId: rid, revision: 1 };
        }
        if (command === 'read_bytes' && groupHandles.has(args?.rid)) {
            const buf = groupHandles.get(args.rid);
            groupHandles.set(args.rid, new app.window.Uint8Array(0));
            return buf;
        }
        if (command === 'plugin:resources|close' && groupHandles.has(args?.rid)) {
            groupHandles.delete(args.rid);
            return;
        }
        if (command === 'group_handle' && args?.request?.action === 'update') {
            return { ok: true };
        }
        return baseInvoke(command, args, options);
    };

    await app.startHost();
    const appMain = await app.load('script.js');
    const appEvents = await app.load('scripts/events.js');
    const appTags = await app.load('scripts/tags.js');
    const appFilters = await app.load('scripts/filters.js');
    const appGroups = await app.load('scripts/group-chats.js');
    const appPowerUser = await app.load('scripts/power-user.js');

    const started = [
        appEvents.event_types.APP_READY,
        appEvents.event_types.SETTINGS_UPDATED,
        appEvents.event_types.EXTENSION_SETTINGS_LOADED,
        appEvents.event_types.CHAT_CHANGED,
    ].map(event => new Promise(resolve => appEvents.eventSource.once(event, resolve)));
    app.window.jQuery.holdReady(false);
    await Promise.race([Promise.all(started), failed]);

    for (const helper of [appMain.entitiesFilter, appGroups.groupCandidatesFilter, appGroups.groupMembersFilter]) {
        helper.setFilterData(appFilters.FILTER_TYPES.TAG, { selected: [], excluded: [] }, true);
        helper.setFilterData(appFilters.FILTER_TYPES.SEARCH, '', true);
        helper.setFilterData(appFilters.FILTER_TYPES.FOLDER, appFilters.FILTER_STATES.UNDEFINED, true);
        helper.setFilterData(appFilters.FILTER_TYPES.FAV, appFilters.FILTER_STATES.UNDEFINED, true);
        helper.setFilterData(appFilters.FILTER_TYPES.GROUP, appFilters.FILTER_STATES.UNDEFINED, true);
    }
    appPowerUser.power_user.show_tag_filters = true;
    appPowerUser.power_user.show_tag_filters_group_candidates = true;
    appPowerUser.power_user.show_tag_filters_group_members = true;

    const alice = makeCharacter('Alice');
    const bob = makeCharacter('Bob');
    const carol = makeCharacter('Carol');
    appMain.characters.splice(0, appMain.characters.length, alice, bob, carol);

    const groupA = {
        id: 'grp-a',
        name: 'Group A',
        chat_id: 'grp-a-chat',
        chats: ['grp-a-chat'],
        members: ['Alice.png'],
        disabled_members: [],
    };
    const groupB = {
        id: 'grp-b',
        name: 'Group B',
        chat_id: 'grp-b-chat',
        chats: ['grp-b-chat'],
        members: ['Carol.png'],
        disabled_members: [],
    };
    appGroups.applyGroupsSnapshot([groupA, groupB]);

    const tagAlice = { id: 't-alice', name: 'AliceTag', folder_type: appTags.TAG_FOLDER_DEFAULT_TYPE, sort_order: 1, color: '', color2: '' };
    const tagBob = { id: 't-bob', name: 'BobTag', folder_type: appTags.TAG_FOLDER_DEFAULT_TYPE, sort_order: 2, color: '', color2: '' };
    const tagCarol = { id: 't-carol', name: 'CarolTag', folder_type: appTags.TAG_FOLDER_DEFAULT_TYPE, sort_order: 3, color: '', color2: '' };
    appTags.loadTagsSettings({
        tags: [tagAlice, tagBob, tagCarol],
        tag_map: {
            'Alice.png': ['t-alice'],
            'Bob.png': ['t-bob'],
            'Carol.png': ['t-carol'],
        },
    });

    const membersFilterEl = app.window.document.querySelector('.rm_group_members_header ~ .rm_tag_controls .rm_tag_filter');
    const candidatesFilterEl = app.window.document.querySelector('#rm_group_add_members_header ~ .rm_tag_controls .rm_tag_filter');
    const filterTagIds = el => Array.from(el.querySelectorAll('.tag:not(.actionable)')).map(node => node.id);
    const absentTagIds = el => Array.from(el.querySelectorAll('.tag.tag-absent')).map(node => node.id);

    async function clickMemberAction(containerSelector, chid, action) {
        const updated = new Promise(resolve => appEvents.eventSource.once(appEvents.event_types.GROUP_UPDATED, resolve));
        const button = app.window.document.querySelector(`${containerSelector} .group_member[data-chid="${chid}"] [data-action="${action}"]`);
        expect(button).not.toBeNull();
        app.window.jQuery(button).trigger('click');
        await Promise.race([updated, failed]);
    }

    // 1. Creating a new group when selected_group is null:
    // candidates list shows all ordinary tags as active; members list starts empty and updates via newGroupMembers.
    appGroups.resetSelectedGroup();
    appGroups.select_group_chats(null, true);
    expect(appGroups.selected_group).toBeNull();
    expect(appGroups.getGroupEditorMembers()).toEqual([]);
    expect(filterTagIds(candidatesFilterEl)).toEqual(['t-alice', 't-bob', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual([]);
    expect(filterTagIds(membersFilterEl)).toEqual([]);

    // Add Bob (chid 1) to newGroupMembers.
    await clickMemberAction('#rm_group_add_members', 1, 'add');
    expect(appGroups.getGroupEditorMembers()).toEqual(['Bob.png']);
    expect(filterTagIds(membersFilterEl)).toEqual(['t-alice', 't-bob', 't-carol']);
    expect(absentTagIds(membersFilterEl)).toEqual(['t-alice', 't-carol']);
    expect(filterTagIds(candidatesFilterEl)).toEqual(['t-alice', 't-bob', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-bob']);

    // Remove Bob from newGroupMembers -> members list clears back to empty, candidates restore all active tags.
    await clickMemberAction('#rm_group_members', 1, 'remove');
    expect(appGroups.getGroupEditorMembers()).toEqual([]);
    expect(filterTagIds(membersFilterEl)).toEqual([]);
    expect(filterTagIds(candidatesFilterEl)).toEqual(['t-alice', 't-bob', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual([]);

    // 2. Creating a new group while background group A (Alice) is still selected_group:
    // candidates & members tag filters must track newGroupMembers, NOT background group A.
    await appGroups.openGroupById('grp-a', { chatId: 'grp-a-chat' });
    expect(appGroups.selected_group).toBe('grp-a');
    expect(absentTagIds(membersFilterEl)).toEqual(['t-bob', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-alice']);

    appGroups.select_group_chats(null, true);
    expect(appGroups.selected_group).toBe('grp-a');
    expect(appGroups.openGroupId).toBeNull();
    expect(appGroups.getGroupEditorMembers()).toEqual([]);
    expect(filterTagIds(membersFilterEl)).toEqual([]);
    expect(filterTagIds(candidatesFilterEl)).toEqual(['t-alice', 't-bob', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual([]);

    await clickMemberAction('#rm_group_add_members', 1, 'add');
    expect(appGroups.selected_group).toBe('grp-a');
    expect(appGroups.getGroupEditorMembers()).toEqual(['Bob.png']);
    expect(absentTagIds(membersFilterEl)).toEqual(['t-alice', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-bob']);

    // A full printCharacters refresh while creating must keep reflecting newGroupMembers, not background group A.
    await appMain.printCharacters();
    expect(absentTagIds(membersFilterEl)).toEqual(['t-alice', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-bob']);

    // 3. Editing an existing group B (openGroupId = 'grp-b') while selected_group is still 'grp-a' (or null):
    // tag filters must reflect group B's members (Carol), not selected_group (Alice).
    appGroups.select_group_chats('grp-b', true);
    expect(appGroups.selected_group).toBe('grp-a');
    expect(appGroups.openGroupId).toBe('grp-b');
    expect(appGroups.getGroupEditorMembers()).toEqual(['Carol.png']);
    expect(filterTagIds(membersFilterEl)).toEqual(['t-alice', 't-bob', 't-carol']);
    expect(absentTagIds(membersFilterEl)).toEqual(['t-alice', 't-bob']);
    expect(filterTagIds(candidatesFilterEl)).toEqual(['t-alice', 't-bob', 't-carol']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-carol']);

    // Also works when editing group B with selected_group unset.
    appGroups.resetSelectedGroup();
    appGroups.select_group_chats('grp-b', true);
    expect(appGroups.selected_group).toBeNull();
    expect(appGroups.openGroupId).toBe('grp-b');
    expect(absentTagIds(membersFilterEl)).toEqual(['t-alice', 't-bob']);
    expect(absentTagIds(candidatesFilterEl)).toEqual(['t-carol']);

    expect(errors).toEqual([]);
});
