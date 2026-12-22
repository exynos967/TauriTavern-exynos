import test from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';

import {
    CRATES,
    MAIN_CRATE_SOURCE_RULES,
    RETIRED_WORKSPACE_PACKAGES,
    checkDirectDependencies,
    checkRetiredWorkspacePackages,
    checkSourceRuleText,
    indexWorkspaceMetadata,
    stripCfgTestProductionLines,
} from '../scripts/check-rust-crate-boundaries.mjs';

function findMainRule(name) {
    const rule = MAIN_CRATE_SOURCE_RULES.find((entry) => entry.name === name);
    assert.ok(rule, `Expected MAIN_CRATE_SOURCE_RULES to contain "${name}"`);
    return rule;
}

test('stripCfgTestProductionLines strips #[cfg(test)] mod tests while preserving exact 1-based line numbers', () => {
    const source = [
        'use std::sync::Arc;',                          // 1
        '',                                             // 2
        'pub fn before_tests() -> usize {',             // 3
        '    1',                                        // 4
        '}',                                            // 5
        '',                                             // 6
        '#[cfg(test)]',                                 // 7
        '#[allow(dead_code)]',                          // 8
        'mod tests {',                                  // 9
        '    use tt_adapter_storage_core::SqliteLibrary;', // 10
        '    use rusqlite::Connection;',                // 11
        '',                                             // 12
        '    #[test]',                                  // 13
        '    fn works() {',                             // 14
        '        assert_eq!(1, 1);',                    // 15
        '    }',                                        // 16
        '}',                                            // 17
        '',                                             // 18
        'pub fn after_tests() -> usize {',              // 19
        '    2',                                        // 20
        '}',                                            // 21
    ].join('\n');

    const lines = stripCfgTestProductionLines(source);
    assert.equal(lines.length, 21);
    assert.equal(lines[0], 'use std::sync::Arc;');
    assert.equal(lines[2], 'pub fn before_tests() -> usize {');
    for (let lineNum = 7; lineNum <= 17; lineNum += 1) {
        assert.equal(lines[lineNum - 1], '', `Expected line ${lineNum} to be stripped`);
    }
    assert.equal(lines[18], 'pub fn after_tests() -> usize {');
    assert.equal(lines[19], '    2');
    assert.equal(lines[20], '}');
});

test('stripCfgTestProductionLines ignores braces inside strings, raw strings, char literals, lifetimes, and comments', () => {
    const source = [
        'pub fn top() {}',                                              // 1
        '#[cfg(test)]',                                                 // 2
        'mod tests {',                                                  // 3
        '    fn helper<\'a>(input: &\'a str) -> &\'a str {',            // 4
        '        let a = "}";',                                         // 5
        '        let b = "\\"}";',                                      // 6
        '        let c = "\\\\";',                                      // 7
        '        let d = r#"}"#;',                                      // 8
        '        let e = r##" "# } "##;',                               // 9
        '        let f = br#"}"#;',                                     // 10
        '        let g = \'}\';',                                       // 11
        '        let h = \'{\';',                                       // 12
        '        let i = \'\\\'\';',                                    // 13
        '        let j = \'\\u{7d}\';',                                 // 14
        '        let k = b\'}\';',                                      // 15
        '        // }',                                                 // 16
        '        /* } */',                                              // 17
        '        /* outer /* inner } */ still comment } */',            // 18
        '        let _ = (a, b, c, d, e, f, g, h, i, j, k);',           // 19
        '        use rusqlite::Connection;',                            // 20
        '        input',                                                // 21
        '    }',                                                        // 22
        '}',                                                            // 23
        'pub fn bottom_production() {',                                 // 24
        '    use rusqlite::Connection;',                                // 25
        '}',                                                            // 26
    ].join('\n');

    const lines = stripCfgTestProductionLines(source);
    assert.equal(lines.length, 26);
    assert.equal(lines[0], 'pub fn top() {}');
    for (let lineNum = 2; lineNum <= 23; lineNum += 1) {
        assert.equal(lines[lineNum - 1], '', `Expected test line ${lineNum} to be stripped`);
    }
    assert.equal(lines[23], 'pub fn bottom_production() {');
    assert.equal(lines[24], '    use rusqlite::Connection;');
    assert.equal(lines[25], '}');
});

test('stripCfgTestProductionLines handles single-line #[cfg(test)] mod declarations, test items, and preserves non-test code', () => {
    const source = [
        'mod production_mod {',                             // 1
        '    pub fn ok() {}',                               // 2
        '}',                                                // 3
        '#[cfg(test)]',                                     // 4
        'mod external_tests;',                              // 5
        '#[cfg(test)]',                                     // 6
        'use tt_adapter_storage_core::{SqliteLibrary};',    // 7
        '#[cfg(test)]',                                     // 8
        'pub(crate) fn helper<T, U>(x: T, y: U)',           // 9
        'where',                                            // 10
        '    T: Clone,',                                    // 11
        '    U: Clone,',                                    // 12
        '{',                                                // 13
        '    let _ = (x, y);',                              // 14
        '}',                                                // 15
        '#[cfg(not(test))]',                                // 16
        'mod prod_only {',                                  // 17
        '    pub fn real_code() {}',                        // 18
        '}',                                                // 19
        '#[cfg(any(dev, debug_assertions, test))]',         // 20
        'use std::sync::Arc;',                              // 21
        '#[cfg_attr(test, derive(Debug))]',                 // 22
        'pub struct RealStruct;',                           // 23
        '// #[cfg(test)]',                                  // 24
        'pub fn after_comment() {}',                        // 25
        'const DOC: &str = r#"#[cfg(test)] mod fake {"#;',  // 26
        'pub fn after_raw_string() {}',                     // 27
    ].join('\n');

    const lines = stripCfgTestProductionLines(source);
    assert.equal(lines.length, 27);
    assert.equal(lines[0], 'mod production_mod {');
    assert.equal(lines[1], '    pub fn ok() {}');
    assert.equal(lines[2], '}');

    for (let lineNum = 4; lineNum <= 15; lineNum += 1) {
        assert.equal(lines[lineNum - 1], '', `Expected line ${lineNum} to be stripped`);
    }

    assert.equal(lines[15], '#[cfg(not(test))]');
    assert.equal(lines[16], 'mod prod_only {');
    assert.equal(lines[17], '    pub fn real_code() {}');
    assert.equal(lines[18], '}');
    assert.equal(lines[19], '#[cfg(any(dev, debug_assertions, test))]');
    assert.equal(lines[20], 'use std::sync::Arc;');
    assert.equal(lines[21], '#[cfg_attr(test, derive(Debug))]');
    assert.equal(lines[22], 'pub struct RealStruct;');
    assert.equal(lines[23], '// #[cfg(test)]');
    assert.equal(lines[24], 'pub fn after_comment() {}');
    assert.equal(lines[25], 'const DOC: &str = r#"#[cfg(test)] mod fake {"#;');
    assert.equal(lines[26], 'pub fn after_raw_string() {}');
});

test('stripCfgTestProductionLines handles #[cfg(test)] enum variants and match arms without consuming enclosing braces', () => {
    const source = [
        'enum Peers {',                             // 1
        '    Live,',                                // 2
        '    #[cfg(test)]',                         // 3
        '    AllowAll,',                            // 4
        '}',                                        // 5
        'impl Peers {',                             // 6
        '    fn check(&self) -> bool {',            // 7
        '        match self {',                     // 8
        '            Self::Live => false,',         // 9
        '            #[cfg(test)]',                 // 10
        '            Self::AllowAll => true,',      // 11
        '        }',                                // 12
        '    }',                                    // 13
        '}',                                        // 14
    ].join('\n');

    const lines = stripCfgTestProductionLines(source);
    assert.equal(lines.length, 14);
    assert.equal(lines[2], '');
    assert.equal(lines[3], '');
    assert.equal(lines[4], '}');
    assert.equal(lines[5], 'impl Peers {');
    assert.equal(lines[9], '');
    assert.equal(lines[10], '');
    assert.equal(lines[11], '        }');
    assert.equal(lines[13], '}');
});

test('MAIN_CRATE_SOURCE_RULES defines presentation commands production boundary and flags production violations while permitting #[cfg(test)]', () => {
    const rule = findMainRule('presentation commands production boundary');
    assert.equal(rule.ignoreCfgTest, true);
    assert.equal(path.basename(rule.root), 'commands');

    const cleanWithTestAdapters = [
        'use std::sync::Arc;',
        'use tt_application::services::world_info_service::WorldInfoService;',
        '',
        'pub async fn list_world_info(svc: Arc<WorldInfoService>) {}',
        '',
        '#[cfg(test)]',
        'mod tests {',
        '    use rusqlite::Connection;',
        '    use tt_adapter_http::HttpClientPool;',
        '    use tt_adapter_media::MediaAvatarImageProcessor;',
        '    use tt_adapter_mcp::McpClient;',
        '    use tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator;',
        '    use tt_adapter_storage_core::sqlite::SqliteLibrary;',
        '    use tt_adapter_storage_userdata::SqliteWorldInfoRepository;',
        '    use tt_adapter_tokenization::MiktikTokenizerRepository;',
        '    use tt_adapter_llm_observability::LlmTrafficFileRecorder;',
        '    use tt_adapter_vector::RedbVectorStore;',
        '    use tt_application::services::prompt_template_service::HostVariableScopeCoordinator;',
        '    static TEST_CACHE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();',
        '}',
    ].join('\n');

    assert.deepEqual(
        checkSourceRuleText(rule, 'src/presentation/commands/sample.rs', cleanWithTestAdapters),
        [],
    );

    const violatingSource = [
        'use rusqlite::Connection;',                                                   // 1
        'use tt_adapter_storage_core::SqliteLibrary;',                                 // 2
        'use tt_adapter_llm_observability::LlmTrafficFileRecorder;',                   // 3
        'use tt_adapter_media::MediaAvatarImageProcessor;',                            // 4
        'use tt_adapter_mcp::McpClient;',                                              // 5
        'use tt_adapter_tokenization::MiktikTokenizerRepository;',                     // 6
        'use tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator;',             // 7
        'static TABLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();',      // 8
        'static CACHE: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| 0);',  // 9
        '#[cfg(test)]',                                                                // 10
        'mod tests {',                                                                 // 11
        '    use rusqlite::Connection;',                                               // 12 (ignored)
        '    use tt_adapter_media::MediaAvatarImageProcessor;',                        // 13 (ignored)
        '}',                                                                           // 14
        'async fn bad_orchestration(coord: &HostVariableScopeCoordinator) {',          // 15
        '    let key = chat_scope_lock_key("c1");',                                    // 16
        '    let loc = chat_locator_lock_key("char", "chat");',                        // 17
        '    let _g = coord.lock_scopes(&[key, loc]).await;',                          // 18
        '    let _g2 = coord.lock_scope("1_global").await;',                           // 19
        '    let _rev = coord.advance_scope_revision("global");',                      // 20
        '    let _cur = coord.current_scope_revision("global");',                      // 21
        '    let _ver = coord.current_variable_revision();',                           // 22
        '    let _ = app_state.services.runtime.host_scope_coordinator.next_variable_revision();', // 23
        '}',                                                                           // 24
    ].join('\n');

    const violations = checkSourceRuleText(rule, 'src/presentation/commands/bad.rs', violatingSource);
    const expectedLineMarkers = [
        'src/presentation/commands/bad.rs:1: presentation commands production boundary direct rusqlite usage:',
        'src/presentation/commands/bad.rs:2: presentation commands production boundary adapter crate usage:',
        'src/presentation/commands/bad.rs:3: presentation commands production boundary adapter crate usage:',
        'src/presentation/commands/bad.rs:4: presentation commands production boundary adapter crate usage:',
        'src/presentation/commands/bad.rs:5: presentation commands production boundary adapter crate usage:',
        'src/presentation/commands/bad.rs:6: presentation commands production boundary adapter crate usage:',
        'src/presentation/commands/bad.rs:7: presentation commands production boundary adapter crate usage:',
        'src/presentation/commands/bad.rs:8: presentation commands production boundary process-global OnceLock:',
        'src/presentation/commands/bad.rs:9: presentation commands production boundary process-global LazyLock:',
        'src/presentation/commands/bad.rs:15: presentation commands production boundary direct HostVariableScopeCoordinator usage:',
        'src/presentation/commands/bad.rs:16: presentation commands production boundary direct host scope lock key:',
        'src/presentation/commands/bad.rs:17: presentation commands production boundary direct chat locator lock key:',
        'src/presentation/commands/bad.rs:18: presentation commands production boundary direct host scope lock:',
        'src/presentation/commands/bad.rs:19: presentation commands production boundary direct host scope lock:',
        'src/presentation/commands/bad.rs:20: presentation commands production boundary direct host scope revision access:',
        'src/presentation/commands/bad.rs:21: presentation commands production boundary direct host scope revision access:',
        'src/presentation/commands/bad.rs:22: presentation commands production boundary direct host scope revision access:',
        'src/presentation/commands/bad.rs:23: presentation commands production boundary direct host_scope_coordinator access:',
        'src/presentation/commands/bad.rs:23: presentation commands production boundary direct host scope revision access:',
    ];

    assert.equal(violations.length, expectedLineMarkers.length);
    for (const marker of expectedLineMarkers) {
        assert.ok(
            violations.some((line) => line.startsWith(marker)),
            `Expected violation starting with:\n  ${marker}\nActual:\n  ${violations.join('\n  ')}`,
        );
    }
    assert.ok(
        !violations.some((line) => line.includes(':12:') || line.includes(':13:')),
        'Lines 12-13 inside #[cfg(test)] mod tests must not be flagged',
    );

    const multilineViolations = checkSourceRuleText(
        rule,
        'src/presentation/commands/multiline.rs',
        [
            'async fn bad_multiline(coord: &dyn std::any::Any) {', // 1
            '    let _g = coord.lock_scopes',                       // 2
            '        (&keys).await;',                               // 3
            '    let _r = coord',                                   // 4
            '        .advance_scope_revision',                      // 5
            '        ("global");',                                  // 6
            '}',                                                    // 7
        ].join('\n'),
    );
    assert.equal(multilineViolations.length, 2);
    assert.ok(
        multilineViolations[0].startsWith('src/presentation/commands/multiline.rs:2: presentation commands production boundary direct host scope lock:'),
        `Expected line-2 multiline lock_scopes violation, got: ${multilineViolations.join('\n')}`,
    );
    assert.ok(
        multilineViolations[1].startsWith('src/presentation/commands/multiline.rs:5: presentation commands production boundary direct host scope revision access:'),
        `Expected line-5 multiline advance_scope_revision violation, got: ${multilineViolations.join('\n')}`,
    );
});

test('stripCfgTestProductionLines preserves sibling production tuple fields after #[cfg(test)] fn() pointer fields', () => {
    const tupleSource = [
        'struct S(',                       // 1
        '    #[cfg(test)] fn(),',          // 2
        '    std::sync::OnceLock<u8>,',    // 3
        ');',                              // 4
    ].join('\n');

    const tupleLines = stripCfgTestProductionLines(tupleSource);
    assert.deepEqual(tupleLines, [
        'struct S(',
        '',
        '    std::sync::OnceLock<u8>,',
        ');',
    ]);

    const rule = findMainRule('presentation commands production boundary');
    const tupleViolations = checkSourceRuleText(rule, 'src/presentation/commands/tuple.rs', tupleSource);
    assert.equal(tupleViolations.length, 1);
    assert.ok(
        tupleViolations[0].startsWith('src/presentation/commands/tuple.rs:3: presentation commands production boundary process-global OnceLock:'),
        `Expected line-3 OnceLock violation, got: ${tupleViolations.join('\n')}`,
    );

    const externPtrSource = [
        'struct F(',                                               // 1
        '    #[cfg(test)] pub unsafe extern "C" fn(u8) -> u8,',    // 2
        '    std::sync::LazyLock<u8>,',                            // 3
        ');',                                                      // 4
        '#[cfg(test)]',                                            // 5
        'pub unsafe extern "C" fn test_only_abi() {',              // 6
        '    let _ = std::sync::OnceLock::<u8>::new();',           // 7
        '}',                                                       // 8
    ].join('\n');

    const externLines = stripCfgTestProductionLines(externPtrSource);
    assert.equal(externLines[0], 'struct F(');
    assert.equal(externLines[1], '');
    assert.equal(externLines[2], '    std::sync::LazyLock<u8>,');
    assert.equal(externLines[3], ');');
    assert.equal(externLines[4], '');
    assert.equal(externLines[5], '');
    assert.equal(externLines[6], '');
    assert.equal(externLines[7], '');

    const externViolations = checkSourceRuleText(rule, 'src/presentation/commands/extern_ptr.rs', externPtrSource);
    assert.equal(externViolations.length, 1);
    assert.ok(
        externViolations[0].startsWith('src/presentation/commands/extern_ptr.rs:3: presentation commands production boundary process-global LazyLock:'),
        `Expected line-3 LazyLock violation, got: ${externViolations.join('\n')}`,
    );

    const genericReturnSource = [
        'struct G(',                                                            // 1
        '    #[cfg(test)] fn() -> Result<u8, std::sync::OnceLock<u8>>,',        // 2
        '    std::sync::LazyLock<u8>,',                                         // 3
        ');',                                                                   // 4
    ].join('\n');

    const genericLines = stripCfgTestProductionLines(genericReturnSource);
    assert.deepEqual(genericLines, [
        'struct G(',
        '',
        '    std::sync::LazyLock<u8>,',
        ');',
    ]);

    const genericViolations = checkSourceRuleText(rule, 'src/presentation/commands/generic_ptr.rs', genericReturnSource);
    assert.equal(genericViolations.length, 1);
    assert.ok(
        genericViolations[0].startsWith('src/presentation/commands/generic_ptr.rs:3: presentation commands production boundary process-global LazyLock:'),
        `Expected line-3 LazyLock violation only (line-2 OnceLock exempted), got: ${genericViolations.join('\n')}`,
    );

    // Whitespace before generic `<` (`Result <u8, ...>`) must still exempt the test field
    const spacedGenericSource = [
        'struct Spaced(',                                                        // 1
        '    #[cfg(test)] fn() -> Result <u8, std::sync::OnceLock<u8>>,',        // 2
        '    std::sync::LazyLock<u8>,',                                          // 3
        ');',                                                                    // 4
    ].join('\n');
    assert.deepEqual(stripCfgTestProductionLines(spacedGenericSource), [
        'struct Spaced(',
        '',
        '    std::sync::LazyLock<u8>,',
        ');',
    ]);
    const spacedViolations = checkSourceRuleText(rule, 'src/presentation/commands/spaced_generic.rs', spacedGenericSource);
    assert.equal(spacedViolations.length, 1);
    assert.ok(
        spacedViolations[0].startsWith('src/presentation/commands/spaced_generic.rs:3: presentation commands production boundary process-global LazyLock:'),
        `Expected line-3 LazyLock violation only for spaced generic, got: ${spacedViolations.join('\n')}`,
    );

    // Comparison operator `<` inside array const expressions (`(1<2)`) or call args (`a < b`, `a < b && c > d`)
    // must NEVER be mistaken for an unclosed generic and must never swallow sibling production fields/args
    const constArrayCmpSource = [
        'struct Cmp(',                                   // 1
        '    #[cfg(test)] [u8; (1<2) as usize],',        // 2
        '    std::sync::LazyLock<u8>,',                  // 3
        ');',                                            // 4
    ].join('\n');
    assert.deepEqual(stripCfgTestProductionLines(constArrayCmpSource), [
        'struct Cmp(',
        '',
        '    std::sync::LazyLock<u8>,',
        ');',
    ]);
    const cmpViolations = checkSourceRuleText(rule, 'src/presentation/commands/cmp_array.rs', constArrayCmpSource);
    assert.equal(cmpViolations.length, 1);
    assert.ok(
        cmpViolations[0].startsWith('src/presentation/commands/cmp_array.rs:3: presentation commands production boundary process-global LazyLock:'),
        `Expected line-3 LazyLock violation after [u8; (1<2) as usize], got: ${cmpViolations.join('\n')}`,
    );

    const callArgCmpSource = [
        'fn check(a: usize, b: usize, c: usize, d: usize) {',    // 1
        '    inspect(',                                           // 2
        '        #[cfg(test)] a < b,',                            // 3
        '        #[cfg(test)] a < b && c > d,',                   // 4
        '        std::sync::OnceLock::<u8>::new(),',              // 5
        '    );',                                                 // 6
        '}',                                                      // 7
    ].join('\n');
    const callArgViolations = checkSourceRuleText(rule, 'src/presentation/commands/call_cmp.rs', callArgCmpSource);
    assert.equal(callArgViolations.length, 1);
    assert.ok(
        callArgViolations[0].startsWith('src/presentation/commands/call_cmp.rs:5: presentation commands production boundary process-global OnceLock:'),
        `Expected line-5 OnceLock violation after comparison args, got: ${callArgViolations.join('\n')}`,
    );

    // Cross-argument `<` ... `>` comparison pairing in call expressions must NEVER swallow sibling production args
    const crossArgCmpSource = [
        'fn f(a: usize, b: usize) {',                                                    // 1
        '    inspect(',                                                                   // 2
        '        #[cfg(test)] a < b,',                                                    // 3
        '        std::sync::OnceLock::<u8>::new().get().is_some() as usize > 0,',         // 4
        '    );',                                                                         // 5
        '    inspect(',                                                                   // 6
        '        #[cfg(test)] a < b,',                                                    // 7
        '        OnceLock > 0,',                                                          // 8
        '    );',                                                                         // 9
        '    inspect(',                                                                   // 10
        '        #[cfg(test)] helper::<u8, std::sync::OnceLock<u8>>(),',                  // 11 (turbofish exempted)
        '        std::sync::LazyLock::new(|| 0),',                                        // 12
        '    );',                                                                         // 13
        '}',                                                                              // 14
    ].join('\n');
    const crossArgViolations = checkSourceRuleText(rule, 'src/presentation/commands/cross_cmp.rs', crossArgCmpSource);
    assert.equal(crossArgViolations.length, 3);
    assert.ok(
        crossArgViolations[0].startsWith('src/presentation/commands/cross_cmp.rs:4: presentation commands production boundary process-global OnceLock:'),
        `Expected line-4 OnceLock violation, got: ${crossArgViolations.join('\n')}`,
    );
    assert.ok(
        crossArgViolations[1].startsWith('src/presentation/commands/cross_cmp.rs:8: presentation commands production boundary process-global OnceLock:'),
        `Expected line-8 OnceLock violation, got: ${crossArgViolations.join('\n')}`,
    );
    assert.ok(
        crossArgViolations[2].startsWith('src/presentation/commands/cross_cmp.rs:12: presentation commands production boundary process-global LazyLock:'),
        `Expected line-12 LazyLock violation, got: ${crossArgViolations.join('\n')}`,
    );
});

test('MAIN_CRATE_SOURCE_RULES defines tt-application no process globals and folds triviumdb isolation into main crate retired crates', () => {
    assert.equal(
        MAIN_CRATE_SOURCE_RULES.find((entry) => entry.name === 'presentation triviumdb isolation'),
        undefined,
        'Expected redundant presentation triviumdb isolation rule to be folded into main crate retired crates',
    );

    const globalsRule = findMainRule('tt-application no process globals');
    assert.equal(globalsRule.ignoreCfgTest, true);
    assert.ok(globalsRule.root.endsWith(path.join('tt-application', 'src')));

    const globalsSample = [
        'static GLOBAL_A: std::sync::OnceLock<String> = std::sync::OnceLock::new();',  // 1
        'static GLOBAL_B: std::sync::LazyLock<String> = std::sync::LazyLock::new(String::new);', // 2
        '#[cfg(test)]',                                                                // 3
        'mod tests {',                                                                 // 4
        '    static TEST_ONLY: std::sync::OnceLock<u32> = std::sync::OnceLock::new();', // 5
        '}',                                                                           // 6
    ].join('\n');
    const globalsViolations = checkSourceRuleText(globalsRule, 'crates/tt-application/src/service.rs', globalsSample);
    assert.equal(globalsViolations.length, 2);
    assert.ok(globalsViolations[0].startsWith('crates/tt-application/src/service.rs:1: tt-application no process globals process-global OnceLock:'));
    assert.ok(globalsViolations[1].startsWith('crates/tt-application/src/service.rs:2: tt-application no process globals process-global LazyLock:'));
});

test('CRATES and RETIRED_WORKSPACE_PACKAGES enforce workspace-wide retirement of tt-adapter-triviumdb and triviumdb', () => {
    assert.equal(
        CRATES.find((entry) => entry.name === 'tt-adapter-triviumdb'),
        undefined,
        'Expected CRATES to exclude retired tt-adapter-triviumdb',
    );
    assert.ok(
        RETIRED_WORKSPACE_PACKAGES.has('tt-adapter-triviumdb'),
        'RETIRED_WORKSPACE_PACKAGES must include "tt-adapter-triviumdb"',
    );
    assert.ok(
        RETIRED_WORKSPACE_PACKAGES.has('triviumdb'),
        'RETIRED_WORKSPACE_PACKAGES must include "triviumdb"',
    );

    assert.ok(CRATES.length >= 19);
    for (const crate of CRATES) {
        assert.ok(
            crate.forbiddenPackages.has('tt-adapter-triviumdb'),
            `${crate.name} must forbid retired package "tt-adapter-triviumdb"`,
        );
        assert.ok(
            crate.forbiddenPackages.has('triviumdb'),
            `${crate.name} must forbid retired package "triviumdb"`,
        );
        const syntheticViolations = checkSourceRuleText(
            crate,
            `crates/${crate.name}/src/lib.rs`,
            'use tt_adapter_triviumdb::TriviumDatabaseBackend;\nuse triviumdb::Database;\n',
        );
        assert.equal(
            syntheticViolations.length,
            2,
            `${crate.name} source patterns must reject both tt_adapter_triviumdb:: and triviumdb::`,
        );
    }

    // Re-introducing tt-adapter-triviumdb as workspace member, direct/renamed dep, or transitive dep
    const reintroducedTriviumMember = indexWorkspaceMetadata({
        workspace_members: ['tauritavern 0.1.0', 'path+file:///repo/crates/tt-adapter-triviumdb#0.1.0'],
        packages: [
            { id: 'tauritavern 0.1.0', name: 'tauritavern', dependencies: [] },
            {
                id: 'path+file:///repo/crates/tt-adapter-triviumdb#0.1.0',
                name: 'tt-adapter-triviumdb',
                dependencies: [],
            },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkRetiredWorkspacePackages(reintroducedTriviumMember), [
        'workspace still contains retired member crate: tt-adapter-triviumdb',
    ]);

    const reintroducedTriviumDeps = indexWorkspaceMetadata({
        workspace_members: ['tauritavern 0.1.0', 'tt-adapter-future 0.1.0'],
        packages: [
            {
                id: 'tauritavern 0.1.0',
                name: 'tauritavern',
                dependencies: [
                    { name: 'tt-adapter-triviumdb', kind: null, optional: false, target: null, rename: null },
                    { name: 'triviumdb', kind: 'dev', optional: true, target: null, rename: 'legacy_trivium' },
                ],
            },
            {
                id: 'tt-adapter-future 0.1.0',
                name: 'tt-adapter-future',
                dependencies: [
                    { name: 'tt-adapter-triviumdb', kind: null, optional: false, target: null, rename: 'db_adapter' },
                    { name: 'triviumdb', kind: null, optional: false, target: null, rename: null },
                ],
            },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkRetiredWorkspacePackages(reintroducedTriviumDeps), [
        'tauritavern Cargo.toml declares retired package: tt-adapter-triviumdb',
        'tauritavern Cargo.toml declares retired package: triviumdb (dev, optional, renamed as legacy_trivium)',
        'tt-adapter-future Cargo.toml declares retired package: tt-adapter-triviumdb (renamed as db_adapter)',
        'tt-adapter-future Cargo.toml declares retired package: triviumdb',
    ]);

    const transitiveTriviumMetadata = indexWorkspaceMetadata({
        workspace_members: ['tauritavern 0.1.0'],
        packages: [
            {
                id: 'tauritavern 0.1.0',
                name: 'tauritavern',
                dependencies: [
                    { name: 'third-party-wrapper', kind: null, optional: false, target: null, rename: null },
                ],
            },
            {
                id: 'registry+https://example.invalid#third-party-wrapper@1.0.0',
                name: 'third-party-wrapper',
                dependencies: [
                    { name: 'triviumdb', kind: null, optional: false, target: null, rename: null },
                    { name: 'tt-adapter-triviumdb', kind: null, optional: false, target: null, rename: null },
                ],
            },
            {
                id: 'registry+https://example.invalid#triviumdb@0.1.0',
                name: 'triviumdb',
                dependencies: [],
            },
            {
                id: 'registry+https://example.invalid#tt-adapter-triviumdb@0.1.0',
                name: 'tt-adapter-triviumdb',
                dependencies: [],
            },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkRetiredWorkspacePackages(transitiveTriviumMetadata), [
        'workspace dependency graph includes retired package: triviumdb (registry+https://example.invalid#triviumdb@0.1.0)',
        'workspace dependency graph includes retired package: tt-adapter-triviumdb (registry+https://example.invalid#tt-adapter-triviumdb@0.1.0)',
    ]);
});

test('CRATES enforces strict two-way isolation for tt-adapter-llm-observability', () => {
    const obsCrate = CRATES.find((entry) => entry.name === 'tt-adapter-llm-observability');
    assert.ok(obsCrate, 'Expected CRATES to include tt-adapter-llm-observability');

    for (const forbidden of [
        'tauri',
        'tauritavern',
        'tt-application',
        'rusqlite',
        'triviumdb',
        'axum',
        'reqwest',
        'jsonwebtoken',
        'tokio-tungstenite',
        'rquickjs',
        'bashkit',
        'rmcp',
        'miktik',
        'image',
        'qrcode',
        'tar',
        'zip',
        'ttsync-core',
        'tt-adapter-http',
        'tt-adapter-llm-http',
        'tt-adapter-media-http',
        'tt-adapter-provider-http',
        'tt-adapter-external-import',
        'tt-adapter-mcp',
        'tt-adapter-tokenization',
        'tt-adapter-sync',
        'tt-adapter-archive',
        'tt-adapter-vector',
        'tt-adapter-triviumdb',
        'tt-adapter-storage-core',
        'tt-adapter-storage-userdata',
        'tt-adapter-media',
        'tt-adapter-quickjs',
        'tt-adapter-prompt-template',
        'tt-adapter-workspace-shell',
    ]) {
        assert.ok(
            obsCrate.forbiddenPackages.has(forbidden),
            `tt-adapter-llm-observability must forbid package "${forbidden}"`,
        );
    }

    const obsSourceViolations = checkSourceRuleText(
        obsCrate,
        'crates/tt-adapter-llm-observability/src/lib.rs',
        [
            'use tauri::AppHandle;',
            'use tt_application::services::Service;',
            'use rusqlite::Connection;',
            'use reqwest::Client;',
            'use tt_adapter_llm_http::LlmHttpClient;',
            'use tt_adapter_media_http::MediaHttpClient;',
            'use tt_adapter_storage_core::SqliteLibrary;',
            'use tt_adapter_storage_userdata::UserStore;',
            'use tt_adapter_triviumdb::TriviumDatabaseBackend;',
            'use triviumdb::Database;',
            'use std::net::TcpStream;',
        ].join('\n'),
    );
    assert.equal(
        obsSourceViolations.length,
        11,
        `tt-adapter-llm-observability source patterns must reject forbidden deps and std::net::, got:\n${obsSourceViolations.join('\n')}`,
    );

    const otherCrates = CRATES.filter((entry) => entry.name !== 'tt-adapter-llm-observability');
    assert.ok(otherCrates.length >= 19);
    for (const crate of otherCrates) {
        assert.ok(
            crate.forbiddenPackages.has('tt-adapter-llm-observability'),
            `${crate.name} must forbid package "tt-adapter-llm-observability"`,
        );
        const syntheticViolations = checkSourceRuleText(
            crate,
            `crates/${crate.name}/src/lib.rs`,
            'use tt_adapter_llm_observability::LlmTrafficFileRecorder;\n',
        );
        assert.equal(
            syntheticViolations.length,
            1,
            `${crate.name} source patterns must reject tt_adapter_llm_observability::`,
        );
    }
});

test('CRATES enforces split and strict mutual isolation for tt-adapter-llm-http and tt-adapter-media-http', () => {
    const llmHttpCrate = CRATES.find((entry) => entry.name === 'tt-adapter-llm-http');
    const mediaHttpCrate = CRATES.find((entry) => entry.name === 'tt-adapter-media-http');
    const retiredProviderCrate = CRATES.find((entry) => entry.name === 'tt-adapter-provider-http');

    assert.ok(llmHttpCrate, 'Expected CRATES to include tt-adapter-llm-http');
    assert.ok(mediaHttpCrate, 'Expected CRATES to include tt-adapter-media-http');
    assert.equal(retiredProviderCrate, undefined, 'Expected CRATES to exclude retired tt-adapter-provider-http');

    // tt-adapter-llm-http forbids tt-adapter-media-http and retired tt-adapter-provider-http
    for (const forbidden of [
        'tt-adapter-media-http',
        'tt-adapter-provider-http',
        'tauri',
        'tauritavern',
        'tt-application',
        'tt-adapter-archive',
        'tt-adapter-sync',
        'tt-adapter-triviumdb',
    ]) {
        assert.ok(
            llmHttpCrate.forbiddenPackages.has(forbidden),
            `tt-adapter-llm-http must forbid package "${forbidden}"`,
        );
    }
    const llmSourceViolations = checkSourceRuleText(
        llmHttpCrate,
        'crates/tt-adapter-llm-http/src/lib.rs',
        [
            'use tt_adapter_media_http::MediaHttpClient;',
            'use tt_adapter_provider_http::LegacyClient;',
        ].join('\n'),
    );
    assert.equal(
        llmSourceViolations.length,
        2,
        `tt-adapter-llm-http source patterns must reject tt_adapter_media_http:: and tt_adapter_provider_http::, got:\n${llmSourceViolations.join('\n')}`,
    );

    // tt-adapter-media-http forbids tt-adapter-llm-http, retired provider-http, jsonwebtoken, and tokio-tungstenite
    // in its transitive dependency tree, and forbids direct Cargo.toml/source usage of tt-contracts
    for (const forbidden of [
        'tt-adapter-llm-http',
        'tt-adapter-provider-http',
        'jsonwebtoken',
        'tokio-tungstenite',
        'tauri',
        'tauritavern',
        'tt-application',
        'tt-adapter-archive',
        'tt-adapter-sync',
        'tt-adapter-triviumdb',
    ]) {
        assert.ok(
            mediaHttpCrate.forbiddenPackages.has(forbidden),
            `tt-adapter-media-http must forbid package "${forbidden}"`,
        );
    }
    const mediaSourceViolations = checkSourceRuleText(
        mediaHttpCrate,
        'crates/tt-adapter-media-http/src/lib.rs',
        [
            'use tt_adapter_llm_http::LlmHttpClient;',
            'use tt_adapter_provider_http::LegacyClient;',
            'use tt_contracts::WirePayload;',
            'tt-contracts = { path = "../tt-contracts" }',
            'use jsonwebtoken::Header;',
            'use tokio_tungstenite::connect_async;',
        ].join('\n'),
    );
    assert.equal(
        mediaSourceViolations.length,
        6,
        `tt-adapter-media-http source patterns must reject tt_adapter_llm_http::, tt_adapter_provider_http::, tt_contracts::, direct tt-contracts manifest dep, jsonwebtoken::, and tokio_tungstenite::, got:\n${mediaSourceViolations.join('\n')}`,
    );

    // Core layers and all other workspace crates must forbid both split HTTP adapters and retired provider-http
    for (const coreCrateName of ['tt-domain', 'tt-ports', 'tt-contracts', 'tt-application']) {
        const coreCrate = CRATES.find((entry) => entry.name === coreCrateName);
        assert.ok(coreCrate, `Expected CRATES to include ${coreCrateName}`);
        for (const forbidden of ['tt-adapter-llm-http', 'tt-adapter-media-http', 'tt-adapter-provider-http']) {
            assert.ok(
                coreCrate.forbiddenPackages.has(forbidden),
                `${coreCrateName} must forbid package "${forbidden}"`,
            );
        }
        const coreViolations = checkSourceRuleText(
            coreCrate,
            `crates/${coreCrateName}/src/lib.rs`,
            [
                'use tt_adapter_llm_http::LlmHttpClient;',
                'use tt_adapter_media_http::MediaHttpClient;',
                'use tt_adapter_provider_http::LegacyClient;',
            ].join('\n'),
        );
        assert.equal(
            coreViolations.length,
            3,
            `${coreCrateName} source patterns must reject tt_adapter_llm_http::, tt_adapter_media_http::, and tt_adapter_provider_http::`,
        );
    }

    for (const crate of CRATES) {
        assert.ok(
            crate.forbiddenPackages.has('tt-adapter-provider-http'),
            `${crate.name} must forbid retired package "tt-adapter-provider-http"`,
        );
        if (crate.name !== 'tt-adapter-llm-http') {
            assert.ok(
                crate.forbiddenPackages.has('tt-adapter-llm-http'),
                `${crate.name} must forbid package "tt-adapter-llm-http"`,
            );
            const violations = checkSourceRuleText(
                crate,
                `crates/${crate.name}/src/lib.rs`,
                'use tt_adapter_llm_http::LlmHttpClient;\n',
            );
            assert.equal(
                violations.length,
                1,
                `${crate.name} source patterns must reject tt_adapter_llm_http::`,
            );
        }
        if (crate.name !== 'tt-adapter-media-http') {
            assert.ok(
                crate.forbiddenPackages.has('tt-adapter-media-http'),
                `${crate.name} must forbid package "tt-adapter-media-http"`,
            );
            const violations = checkSourceRuleText(
                crate,
                `crates/${crate.name}/src/lib.rs`,
                'use tt_adapter_media_http::MediaHttpClient;\n',
            );
            assert.equal(
                violations.length,
                1,
                `${crate.name} source patterns must reject tt_adapter_media_http::`,
            );
        }
    }
});

test('checkDirectDependencies blocks direct and Cargo-renamed tt-contracts on tt-adapter-media-http', () => {
    const mediaHttpCrate = CRATES.find((entry) => entry.name === 'tt-adapter-media-http');
    assert.ok(mediaHttpCrate, 'Expected CRATES to include tt-adapter-media-http');
    assert.ok(
        mediaHttpCrate.forbiddenDirectPackages.has('tt-contracts'),
        'tt-adapter-media-http must declare forbiddenDirectPackages containing "tt-contracts"',
    );

    const cleanMetadata = indexWorkspaceMetadata({
        workspace_members: ['tt-adapter-media-http 0.1.0', 'tt-ports 0.1.0', 'tt-contracts 0.1.0'],
        packages: [
            {
                id: 'tt-adapter-media-http 0.1.0',
                name: 'tt-adapter-media-http',
                dependencies: [
                    { name: 'tt-ports', kind: null, optional: false, target: null, rename: null },
                    { name: 'tt-domain', kind: null, optional: false, target: null, rename: null },
                ],
            },
            {
                id: 'tt-ports 0.1.0',
                name: 'tt-ports',
                dependencies: [
                    { name: 'tt-contracts', kind: null, optional: false, target: null, rename: null },
                ],
            },
            {
                id: 'tt-contracts 0.1.0',
                name: 'tt-contracts',
                dependencies: [],
            },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkDirectDependencies(mediaHttpCrate, cleanMetadata), []);

    const violatingMetadata = indexWorkspaceMetadata({
        workspace_members: ['tt-adapter-media-http 0.1.0'],
        packages: [
            {
                id: 'tt-adapter-media-http 0.1.0',
                name: 'tt-adapter-media-http',
                dependencies: [
                    { name: 'tt-ports', kind: null, optional: false, target: null, rename: null },
                    { name: 'tt-contracts', kind: null, optional: false, target: null, rename: null },
                    {
                        name: 'tt-contracts',
                        kind: null,
                        optional: false,
                        target: null,
                        rename: 'contracts_alias',
                    },
                    {
                        name: 'tt-contracts',
                        kind: 'dev',
                        optional: true,
                        target: 'cfg(unix)',
                        rename: 'contracts_dev_alias',
                    },
                ],
            },
        ],
        resolve: { nodes: [] },
    });

    const violations = checkDirectDependencies(mediaHttpCrate, violatingMetadata);
    assert.deepEqual(violations, [
        'tt-adapter-media-http Cargo.toml declares forbidden dependency: tt-contracts',
        'tt-adapter-media-http Cargo.toml declares forbidden dependency: tt-contracts (renamed as contracts_alias)',
        'tt-adapter-media-http Cargo.toml declares forbidden dependency: tt-contracts (dev, optional, cfg(unix), renamed as contracts_dev_alias)',
    ]);
});

test('checkRetiredWorkspacePackages blocks retired member crates, workspace member direct/renamed deps, and transitive graph packages', () => {
    assert.ok(
        RETIRED_WORKSPACE_PACKAGES.has('tt-adapter-provider-http'),
        'RETIRED_WORKSPACE_PACKAGES must include "tt-adapter-provider-http"',
    );

    const cleanMetadata = indexWorkspaceMetadata({
        workspace_members: ['tauritavern 0.1.0', 'tt-adapter-llm-http 0.1.0', 'tt-adapter-media-http 0.1.0'],
        packages: [
            {
                id: 'tauritavern 0.1.0',
                name: 'tauritavern',
                dependencies: [
                    { name: 'tt-adapter-llm-http', kind: null, optional: false, target: null, rename: null },
                    { name: 'tt-adapter-media-http', kind: null, optional: false, target: null, rename: null },
                ],
            },
            { id: 'tt-adapter-llm-http 0.1.0', name: 'tt-adapter-llm-http', dependencies: [] },
            { id: 'tt-adapter-media-http 0.1.0', name: 'tt-adapter-media-http', dependencies: [] },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkRetiredWorkspacePackages(cleanMetadata), []);

    // 1. Re-introducing tt-adapter-provider-http as a workspace member
    const reintroducedMemberMetadata = indexWorkspaceMetadata({
        workspace_members: ['tauritavern 0.1.0', 'path+file:///repo/crates/tt-adapter-provider-http#0.1.0'],
        packages: [
            { id: 'tauritavern 0.1.0', name: 'tauritavern', dependencies: [] },
            {
                id: 'path+file:///repo/crates/tt-adapter-provider-http#0.1.0',
                name: 'tt-adapter-provider-http',
                dependencies: [],
            },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkRetiredWorkspacePackages(reintroducedMemberMetadata), [
        'workspace still contains retired member crate: tt-adapter-provider-http',
    ]);

    // 2. Host crate tauritavern and unlisted new workspace member tt-adapter-future declaring
    //    tt-adapter-provider-http directly or via Cargo rename alias
    const memberDepMetadata = indexWorkspaceMetadata({
        workspace_members: ['tauritavern 0.1.0', 'tt-adapter-future 0.1.0'],
        packages: [
            {
                id: 'tauritavern 0.1.0',
                name: 'tauritavern',
                dependencies: [
                    {
                        name: 'tt-adapter-provider-http',
                        kind: null,
                        optional: false,
                        target: null,
                        rename: null,
                    },
                ],
            },
            {
                id: 'tt-adapter-future 0.1.0',
                name: 'tt-adapter-future',
                dependencies: [
                    {
                        name: 'tt-adapter-provider-http',
                        kind: 'dev',
                        optional: true,
                        target: null,
                        rename: 'legacy_provider',
                    },
                ],
            },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkRetiredWorkspacePackages(memberDepMetadata), [
        'tauritavern Cargo.toml declares retired package: tt-adapter-provider-http',
        'tt-adapter-future Cargo.toml declares retired package: tt-adapter-provider-http (dev, optional, renamed as legacy_provider)',
    ]);

    // 3. Transitive resolved package in metadata.packages named tt-adapter-provider-http
    const transitiveMetadata = indexWorkspaceMetadata({
        workspace_members: ['tauritavern 0.1.0'],
        packages: [
            {
                id: 'tauritavern 0.1.0',
                name: 'tauritavern',
                dependencies: [
                    { name: 'third-party-wrapper', kind: null, optional: false, target: null, rename: null },
                ],
            },
            {
                id: 'registry+https://example.invalid#third-party-wrapper@1.0.0',
                name: 'third-party-wrapper',
                dependencies: [
                    { name: 'tt-adapter-provider-http', kind: null, optional: false, target: null, rename: null },
                ],
            },
            {
                id: 'registry+https://example.invalid#tt-adapter-provider-http@0.1.0',
                name: 'tt-adapter-provider-http',
                dependencies: [],
            },
        ],
        resolve: { nodes: [] },
    });
    assert.deepEqual(checkRetiredWorkspacePackages(transitiveMetadata), [
        'workspace dependency graph includes retired package: tt-adapter-provider-http (registry+https://example.invalid#tt-adapter-provider-http@0.1.0)',
    ]);
});

test('MAIN_CRATE_SOURCE_RULES rejects retired crate usage in host crate tauritavern/src', () => {
    const retiredRule = findMainRule('main crate retired crates');
    assert.equal(retiredRule.ignoreCfgTest, false);
    assert.ok(retiredRule.root.endsWith(path.join('tauritavern', 'src')));

    assert.deepEqual(
        checkSourceRuleText(
            retiredRule,
            'src/app/bootstrap.rs',
            [
                'use tt_adapter_llm_http::LlmHttpClient;',
                'use tt_adapter_llm_observability::LlmTrafficFileRecorder;',
                'use tt_adapter_media_http::MediaHttpClient;',
            ].join('\n'),
        ),
        [],
    );

    const violations = checkSourceRuleText(
        retiredRule,
        'src/app/bootstrap.rs',
        [
            'use tt_adapter_provider_http::LegacyClient;', // 1
            'use tt_adapter_triviumdb::TriviumDatabaseBackend;', // 2
            'use triviumdb::Database;',                    // 3
            '#[cfg(test)]',                                // 4
            'mod tests {',                                 // 5
            '    use tt_adapter_provider_http::MockClient;', // 6
            '    use tt_adapter_triviumdb::MockTrivium;',  // 7
            '    use triviumdb::TempDb;',                  // 8
            '}',                                           // 9
        ].join('\n'),
    );
    assert.equal(violations.length, 6);
    assert.ok(
        violations[0].startsWith('src/app/bootstrap.rs:1: main crate retired crates tt-adapter-provider-http:'),
        `Expected line-1 retired provider-http violation, got: ${violations.join('\n')}`,
    );
    assert.ok(
        violations[1].startsWith('src/app/bootstrap.rs:2: main crate retired crates tt-adapter-triviumdb:'),
        `Expected line-2 retired triviumdb adapter violation, got: ${violations.join('\n')}`,
    );
    assert.ok(
        violations[2].startsWith('src/app/bootstrap.rs:3: main crate retired crates triviumdb:'),
        `Expected line-3 retired triviumdb violation, got: ${violations.join('\n')}`,
    );
    assert.ok(
        violations[3].startsWith('src/app/bootstrap.rs:6: main crate retired crates tt-adapter-provider-http:'),
        `Expected line-6 retired provider-http violation even in #[cfg(test)], got: ${violations.join('\n')}`,
    );
    assert.ok(
        violations[4].startsWith('src/app/bootstrap.rs:7: main crate retired crates tt-adapter-triviumdb:'),
        `Expected line-7 retired triviumdb adapter violation even in #[cfg(test)], got: ${violations.join('\n')}`,
    );
    assert.ok(
        violations[5].startsWith('src/app/bootstrap.rs:8: main crate retired crates triviumdb:'),
        `Expected line-8 retired triviumdb violation even in #[cfg(test)], got: ${violations.join('\n')}`,
    );
});

test('only the composition root may consume the extension adapter', () => {
    assert.ok(CRATES.some(crate => crate.name === 'tt-adapter-extension'));
    for (const crate of CRATES.filter(crate => crate.name !== 'tt-adapter-extension')) {
        assert.ok(crate.forbiddenPackages.has('tt-adapter-extension'), crate.name);
        const violations = checkSourceRuleText(crate, 'src/lib.rs', 'use tt_adapter_extension::FileExtensionRepository;');
        assert.ok(violations.length, crate.name);
    }
});
