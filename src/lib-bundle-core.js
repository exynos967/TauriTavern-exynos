// Core library bundle for TauriTavern.
//
// Keep the synchronous /lib.js ABI here. Libraries with an intentionally async
// API live in lib-bundle-optional.js and are loaded via `lib.js` on demand.

import lodash from 'lodash';
import Fuse from 'fuse.js';
import DOMPurify from 'dompurify';
import localforage from 'localforage';
import Handlebars from 'handlebars';
import css from '@adobe/css-tools';
import Bowser from 'bowser';
import DiffMatchPatch from 'diff-match-patch';
import SVGInject from '@iconfu/svg-inject';
import showdown from 'showdown';
import moment from 'moment';
import seedrandom from 'seedrandom';
import * as Popper from '@popperjs/core';
import droll from 'droll';
import morphdom from 'morphdom';
import yaml from 'yaml';
import { createToken, Lexer, CstParser } from 'chevrotain';
import jsSha256Module from 'js-sha256';
import {
    Virtualizer,
    defaultRangeExtractor,
    observeElementOffset,
    observeElementRect,
} from '@tanstack/virtual-core';

const chevrotain = { createToken, Lexer, CstParser };
const jsSha256 = jsSha256Module.sha256 ?? jsSha256Module;

const libBundle = {
    lodash,
    Fuse,
    DOMPurify,
    localforage,
    Handlebars,
    css,
    Bowser,
    DiffMatchPatch,
    SVGInject,
    showdown,
    moment,
    seedrandom,
    Popper,
    droll,
    morphdom,
    yaml,
    chevrotain,
    sha256: jsSha256,
    Virtualizer,
    defaultRangeExtractor,
    observeElementOffset,
    observeElementRect,
    initialized: true,
};

export {
    lodash,
    Fuse,
    DOMPurify,
    localforage,
    Handlebars,
    css,
    Bowser,
    DiffMatchPatch,
    SVGInject,
    showdown,
    moment,
    seedrandom,
    Popper,
    droll,
    morphdom,
    yaml,
    chevrotain,
    jsSha256 as sha256,
    Virtualizer,
    defaultRangeExtractor,
    observeElementOffset,
    observeElementRect,
};

export default libBundle;
