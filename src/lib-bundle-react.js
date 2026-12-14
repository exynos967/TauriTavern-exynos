// Shared React runtime bundle for all first-party UI client islands.
//
// First-party Rspack configs externalize react / react-dom / jsx-runtime /
// compiler-runtime to this module so all islands share one React 19 instance
// without duplicating ~180 KiB of runtime code across 8 bundles.

import React from 'react';
import ReactDOM from 'react-dom';
import * as ReactDOMClient from 'react-dom/client';
import * as JsxRuntime from 'react/jsx-runtime';
import * as JsxDevRuntime from 'react/jsx-dev-runtime';
import * as ReactCompilerRuntime from 'react/compiler-runtime';

export {
    React,
    ReactDOM,
    ReactDOMClient,
    JsxRuntime,
    JsxDevRuntime,
    ReactCompilerRuntime,
};
