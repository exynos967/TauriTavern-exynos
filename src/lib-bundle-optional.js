// Optional library bundle for TauriTavern.
//
// Contains heavy or cold-path libraries exposed through intentionally async
// helpers in `src/lib.js`. Uses highlight.js core with mainstream language
// grammars rather than bundling all 192 highlight.js definitions.

import hljs from 'highlight.js/lib/core';
import bash from 'highlight.js/lib/languages/bash';
import c from 'highlight.js/lib/languages/c';
import cmake from 'highlight.js/lib/languages/cmake';
import cpp from 'highlight.js/lib/languages/cpp';
import csharp from 'highlight.js/lib/languages/csharp';
import css from 'highlight.js/lib/languages/css';
import dart from 'highlight.js/lib/languages/dart';
import diff from 'highlight.js/lib/languages/diff';
import dockerfile from 'highlight.js/lib/languages/dockerfile';
import dos from 'highlight.js/lib/languages/dos';
import elixir from 'highlight.js/lib/languages/elixir';
import go from 'highlight.js/lib/languages/go';
import graphql from 'highlight.js/lib/languages/graphql';
import haskell from 'highlight.js/lib/languages/haskell';
import http from 'highlight.js/lib/languages/http';
import ini from 'highlight.js/lib/languages/ini';
import java from 'highlight.js/lib/languages/java';
import javascript from 'highlight.js/lib/languages/javascript';
import json from 'highlight.js/lib/languages/json';
import kotlin from 'highlight.js/lib/languages/kotlin';
import latex from 'highlight.js/lib/languages/latex';
import less from 'highlight.js/lib/languages/less';
import lua from 'highlight.js/lib/languages/lua';
import makefile from 'highlight.js/lib/languages/makefile';
import markdown from 'highlight.js/lib/languages/markdown';
import nginx from 'highlight.js/lib/languages/nginx';
import perl from 'highlight.js/lib/languages/perl';
import php from 'highlight.js/lib/languages/php';
import plaintext from 'highlight.js/lib/languages/plaintext';
import powershell from 'highlight.js/lib/languages/powershell';
import python from 'highlight.js/lib/languages/python';
import r from 'highlight.js/lib/languages/r';
import ruby from 'highlight.js/lib/languages/ruby';
import rust from 'highlight.js/lib/languages/rust';
import scala from 'highlight.js/lib/languages/scala';
import scss from 'highlight.js/lib/languages/scss';
import shell from 'highlight.js/lib/languages/shell';
import sql from 'highlight.js/lib/languages/sql';
import swift from 'highlight.js/lib/languages/swift';
import typescript from 'highlight.js/lib/languages/typescript';
import xml from 'highlight.js/lib/languages/xml';
import yaml from 'highlight.js/lib/languages/yaml';
import { isProbablyReaderable, Readability } from '@mozilla/readability';
import { gzip, gzipSync } from 'fflate';

const HLJS_LANGUAGES = [
    ['bash', bash],
    ['c', c],
    ['cmake', cmake],
    ['cpp', cpp],
    ['csharp', csharp],
    ['css', css],
    ['dart', dart],
    ['diff', diff],
    ['dockerfile', dockerfile],
    ['dos', dos],
    ['elixir', elixir],
    ['go', go],
    ['graphql', graphql],
    ['haskell', haskell],
    ['http', http],
    ['ini', ini],
    ['java', java],
    ['javascript', javascript],
    ['json', json],
    ['kotlin', kotlin],
    ['latex', latex],
    ['less', less],
    ['lua', lua],
    ['makefile', makefile],
    ['markdown', markdown],
    ['nginx', nginx],
    ['perl', perl],
    ['php', php],
    ['plaintext', plaintext],
    ['powershell', powershell],
    ['python', python],
    ['r', r],
    ['ruby', ruby],
    ['rust', rust],
    ['scala', scala],
    ['scss', scss],
    ['shell', shell],
    ['sql', sql],
    ['swift', swift],
    ['typescript', typescript],
    ['xml', xml],
    ['yaml', yaml],
];

for (const [name, language] of HLJS_LANGUAGES) {
    hljs.registerLanguage(name, language);
}

const optionalBundle = {
    hljs,
    Readability,
    isProbablyReaderable,
    gzip,
    gzipSync,
    initialized: true,
};

export {
    hljs,
    Readability,
    isProbablyReaderable,
    gzip,
    gzipSync,
};

export default optionalBundle;
