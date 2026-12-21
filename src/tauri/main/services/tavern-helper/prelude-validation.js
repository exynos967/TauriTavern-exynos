// @ts-check

import { createMirrorValidationCore } from './mirror-validation.js';

/**
 * Prelude validation body generated directly from Host's `createMirrorValidationCore`.
 * Because the self-contained factory has zero external closure references, Host and Prelude
 * execute the exact same validation implementation even under production minification.
 */
export const PRELUDE_VALIDATION_BODY = `
  const {
    normalizeChatRef,
    deriveDirectChatKey,
    deriveExplicitChatKey,
    deriveChatKey: deriveSandboxChatKey,
    deriveCharacterKey: deriveSandboxCharKey,
    isRealChatSwitch,
    collectValidationBoxes,
    readConsistentEpochs,
    isScriptIdentityValid,
    isScriptMetaValid,
    isEnvelopeScriptIdentityValid,
    isIncomingChatRefValid,
    validateMirrorIdentityAndEpoch,
    isRawSnapshotDtoPayload,
    normalizeCharBooks,
    extractNonEmptyCharBooks,
    hasMirrorChatData,
    isScriptMetaOnlyPayload,
    getPendingScopeMatches,
    computeInitialPendingScopes,
    isStaleMirrorSnapshot,
    readChatDataRevision,
  } = (${createMirrorValidationCore.toString()})();
`;
