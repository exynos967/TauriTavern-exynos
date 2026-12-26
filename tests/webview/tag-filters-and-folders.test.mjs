import { afterAll, expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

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
