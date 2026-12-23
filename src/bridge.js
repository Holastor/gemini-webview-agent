/*
 * Google AI Studio <-> local Rust agent bridge.
 *
 * This file is injected by wry as an initialization script. It runs only in
 * the top-level frame of https://aistudio.google.com. Other Google properties
 * therefore cannot reach the local tools even though the WebView can navigate
 * to them (for example during sign-in). Every 800 ms it looks for unanswered
 * <ms-function-call-chunk> cards, packages all currently pending calls into one
 * batch, and sends the batch to Rust via window.ipc.postMessage.
 *
 * Rust executes the calls asynchronously and later invokes
 * window.__aistudioAgentBridge.deliver(...). All response inputs are then
 * filled with the native HTMLInputElement value setter and a single active Send
 * button is clicked, keeping one function-response turn intact.
 */
(function () {
  'use strict';

  const CARD_SELECTOR = 'ms-function-call-chunk';
  const TITLE_SELECTOR = '.title-text';
  const ARGUMENTS_SELECTOR = 'pre code';
  const RESPONSE_INPUT_SELECTOR = 'ms-input-field.function-response-input input';
  const SUBMIT_BUTTON_SELECTOR = 'form.input-form button[type="submit"]';

  const POLL_INTERVAL_MS = 800;
  const SUBMIT_DELAY_MS = 300;
  const SUBMIT_RETRY_MS = 250;
  const SUBMIT_MAX_ATTEMPTS = 4;
  const SUBMIT_ROUND_DELAY_MS = 500;
  const SUBMIT_CARD_GONE_GRACE_MS = 5000;
  const SUBMIT_WARNING_INTERVAL = 4;
  const CONFIG_REQUEST_RETRY_MS = 2000;
  const AUTO_INJECT_RETRY_MS = 2000;
  const TURN_COMPLETION_POLL_MS = 250;
  const TURN_SETTLE_MS = 800;
  const TURN_GENERATION_START_TIMEOUT_MS = 30000;
  const SETUP_BUTTON_ID = 'aistudio-agent-reapply-setup';
  const SETUP_STYLE_ID = 'aistudio-agent-reapply-style';
  const CONFIRM_HOST_ID = 'aistudio-agent-confirm-host';
  const CONFIRM_CARD_ID = 'aistudio-agent-confirm-card';
  const CONFIRM_BADGE_ID = 'aistudio-agent-confirm-badge';
  const CONFIRM_TOOL_ID = 'aistudio-agent-confirm-tool';
  const CONFIRM_SUMMARY_ID = 'aistudio-agent-confirm-summary';
  const CONFIRM_COPY_ID = 'aistudio-agent-confirm-copy';
  const CONFIRM_DETAILS_ID = 'aistudio-agent-confirm-details';
  const CONFIRM_DIFF_ID = 'aistudio-agent-confirm-diff';
  const CONFIRM_NOTE_ID = 'aistudio-agent-confirm-note';
  const CONFIRM_ACCEPT_ID = 'aistudio-agent-confirm-accept';
  const CONFIRM_DENY_ID = 'aistudio-agent-confirm-deny';
  const CONFIRM_REMEMBER_ID = 'aistudio-agent-confirm-remember';
  const CONFIRM_RESET_ID = 'aistudio-agent-reset-remembered';
  const CONFIRM_STYLE_ID = 'aistudio-agent-confirm-style';
  const PROMPT_COMPOSER_SELECTORS = [
    'ms-prompt-box',
    'ms-prompt-input-wrapper',
    'form.input-form',
    'ms-prompt-input',
  ];
  const CONFIRM_BADGE_COLORS = {
    EDIT: { fg: '#8ab4f8', bg: 'rgba(138, 180, 248, 0.16)' },
    WRITE: { fg: '#81c995', bg: 'rgba(129, 201, 149, 0.16)' },
    DELETE: { fg: '#f28b82', bg: 'rgba(242, 139, 130, 0.16)' },
    MOVE: { fg: '#fdd663', bg: 'rgba(253, 214, 99, 0.16)' },
    REVERT: { fg: '#ff8bcb', bg: 'rgba(255, 139, 203, 0.16)' },
    SHELL: { fg: '#c58af9', bg: 'rgba(197, 138, 249, 0.16)' },
  };
  const PROMPT_TEXTAREA_SELECTORS = [
    'textarea[aria-label="Enter a prompt"]',
    'ms-prompt-input-wrapper textarea',
    'ms-prompt-box textarea',
    'ms-prompt-input-wrapper textarea[aria-label*="prompt" i]',
    'ms-chunk-input textarea',
    'ms-prompt-box ms-autosize-textarea textarea',
    'textarea.textarea',
  ];
  const SYSTEM_INSTRUCTION_SELECTORS = [
    'textarea[aria-label*="system instruction" i]',
    'textarea[placeholder*="system instruction" i]',
    'textarea[placeholder*="tone and style" i]',
    'textarea[aria-label*="tone and style" i]',
    '[data-test-id*="system-instruction" i] textarea',
    '[data-test-id*="systemInstruction" i] textarea',
    'ms-system-instructions textarea',
    'ms-system-instruction textarea',
  ];
  const SYSTEM_INSTRUCTION_TRIGGER_SELECTORS = [
    'button.system-instructions-card',
    'ms-system-instructions-panel button[aria-label="System instructions"]',
    'ms-system-instructions-panel button',
  ];
  const FUNCTION_CALLING_CONTAINER_SELECTORS = [
    '[data-test-id="functionCallingTooltip"]',
    '[data-test-id="function-calling-tooltip"]',
    '[data-test-id*="functionCalling" i]',
    'ms-function-calling',
    'ms-function-declarations',
  ];
  const GENERATING_SELECTORS = [
    'button[aria-label="Stop"]',
    'button[aria-label*="stop generating" i]',
    'button[aria-label*="stop response" i]',
    'button[aria-label*="stop run" i]',
    'ms-run-button button[aria-label*="stop" i]',
    'button.stoppable-spinner',
    '.stoppable-spinner',
  ];
  const RUN_BUTTON_SELECTORS = [
    'ms-run-button .run-button-label',
    '.run-button-label',
    'ms-run-button button',
    'button.ctrl-enter-submits',
    '.composer-send-button button',
  ];
  const LOG_PREFIX = '[aistudio-local-agent]';
  const AI_STUDIO_HOSTNAME = 'aistudio.google.com';

  class CardUnavailableError extends Error {
    constructor(message) {
      super(message);
      this.name = 'CardUnavailableError';
    }
  }

  function isSupportedTopLevelPage() {
    if (location.protocol !== 'https:') return false;
    if (location.hostname.toLowerCase() !== AI_STUDIO_HOSTNAME) return false;
    try {
      if (window.top !== window) return false;
    } catch (_error) {
      return false;
    }
    return true;
  }

  if (!isSupportedTopLevelPage()) return;
  if (window.__aistudioAgentBridge) return;

  const inputValueDescriptor = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    'value'
  );
  const nativeInputValueSetter =
    inputValueDescriptor && typeof inputValueDescriptor.set === 'function'
      ? inputValueDescriptor.set
      : null;

  const claimedCards = new WeakSet();
  const inflightBatches = new Map();
  let busy = false;
  let idSequence = 0;
  let lastWaitingLog = '';
  let bridgeConfig = null;
  let lastConfigRequestAt = 0;
  let setupApplyPromise = null;
  let autoInjectInFlight = false;
  let autoInjectCompletedForEmptyChat = false;
  let autoInjectLastAttemptAt = 0;
  let setupUiMounted = false;
  let newChatListenerInstalled = false;
  let completionCycle = 0;
  const rememberedConfirmations = new Set();
  const confirmationQueue = [];
  let activeConfirmation = null;
  let confirmationUiInstalled = false;

  function log(...args) {
    try {
      console.log(LOG_PREFIX, ...args);
    } catch (_error) {
      /* Logging must never break the bridge. */
    }
  }

  function warn(...args) {
    try {
      console.warn(LOG_PREFIX, ...args);
    } catch (_error) {
      /* Logging must never break the bridge. */
    }
  }

  function delay(milliseconds) {
    return new Promise((resolve) => setTimeout(resolve, milliseconds));
  }

  function newId(prefix) {
    if (window.crypto && typeof window.crypto.randomUUID === 'function') {
      return prefix + '-' + window.crypto.randomUUID();
    }
    idSequence += 1;
    const timestamp = Date.now().toString(36);
    const sequence = idSequence.toString(36);
    const random = Math.random().toString(36).slice(2, 10);
    return prefix + '-' + timestamp + '-' + sequence + '-' + random;
  }

  function readFunctionName(card) {
    const title = card.querySelector(TITLE_SELECTOR);
    if (!title) return '';
    return (title.textContent || '').trim();
  }

  function readArguments(card) {
    const code = card.querySelector(ARGUMENTS_SELECTOR);
    if (!code) return { ok: false, reason: 'arguments block is not rendered yet' };
    const raw = (code.textContent || '').trim();
    if (!raw) return { ok: false, reason: 'arguments JSON is still empty' };

    let parsed;
    try {
      parsed = JSON.parse(raw);
    } catch (_error) {
      return { ok: false, reason: 'arguments JSON is still streaming' };
    }
    // Valid JSON is forwarded as-is. If the model produced an array or a
    // primitive despite the object schema, Rust answers with a structured
    // validation error so the model can correct itself instead of the bridge
    // waiting forever for a "complete" card.
    return { ok: true, arguments: parsed, raw };
  }

  /**
   * A pending card is one that still has a response input and has not already
   * been claimed by this bridge. Cards that were answered (manually or by us)
   * no longer expose the response input, so historical cards do not block new
   * batches.
   */
  function collectPendingCards() {
    const pending = [];
    const cards = document.querySelectorAll(CARD_SELECTOR);
    for (const card of cards) {
      if (claimedCards.has(card)) continue;
      if (!card.querySelector(RESPONSE_INPUT_SELECTOR)) continue;
      pending.push(card);
    }
    return pending;
  }

  function noteWaiting(signature, details) {
    if (signature === lastWaitingLog) return;
    lastWaitingLog = signature;
    log('Waiting for a complete function call:', details);
  }

  function poll() {
    if (!bridgeConfig && Date.now() - lastConfigRequestAt >= CONFIG_REQUEST_RETRY_MS) {
      requestConfig();
    }
    if (bridgeConfig && bridgeConfig.auto_inject_setup) maybeAutoInject();
    if (busy || inflightBatches.size > 0) return;
    if (!window.ipc || typeof window.ipc.postMessage !== 'function') return;

    const pendingCards = collectPendingCards();
    if (pendingCards.length === 0) return;

    if (isGenerating()) {
      noteWaiting('still-generating', 'model is still streaming this turn');
      return;
    }

    const entries = [];
    for (const card of pendingCards) {
      const name = readFunctionName(card);
      if (!name) {
        noteWaiting('missing-title', 'a function call card has no .title-text yet');
        return;
      }

      const parsed = readArguments(card);
      if (!parsed.ok) {
        // One half-streamed call must hold back the whole screen batch;
        // otherwise the same model turn would be answered in two submissions.
        noteWaiting('bad-arguments:' + name + ':' + parsed.reason, name + ': ' + parsed.reason);
        return;
      }

      entries.push({
        card,
        liveCard: card,
        name,
        arguments: parsed.arguments,
        argumentsKey: JSON.stringify(parsed.arguments),
        request_id: newId('req'),
      });
    }

    const batchId = newId('batch');
    const requests = entries.map((entry) => ({
      request_id: entry.request_id,
      name: entry.name,
      arguments: entry.arguments,
    }));

    for (const entry of entries) claimedCards.add(entry.card);
    inflightBatches.set(batchId, {
      id: batchId,
      entries,
      requests,
    });
    lastWaitingLog = '';

    const message = {
      type: 'tool_batch',
      batch_id: batchId,
      requests,
    };

    log(
      'Dispatching batch',
      batchId,
      'with',
      entries.length,
      'call(s):',
      entries.map((entry) => entry.name).join(', ')
    );

    try {
      window.ipc.postMessage(JSON.stringify(message));
    } catch (error) {
      inflightBatches.delete(batchId);
      for (const entry of entries) claimedCards.delete(entry.card);
      warn('Failed to post batch to Rust:', error);
    }
  }

  function setNativeInputValue(input, value) {
    if (nativeInputValueSetter) {
      // Angular tracks the value setter; assignment through the prototype
      // setter plus input/change events updates both the DOM and ngModel.
      nativeInputValueSetter.call(input, value);
    } else {
      input.value = value;
    }
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new Event('change', { bubbles: true }));
  }

  function cardMatchesEntry(card, entry) {
    if (!card || !card.isConnected) return false;
    if (!card.querySelector(RESPONSE_INPUT_SELECTOR)) return false;
    if (readFunctionName(card) !== entry.name) return false;
    const parsed = readArguments(card);
    return parsed.ok && JSON.stringify(parsed.arguments) === entry.argumentsKey;
  }

  /**
   * Angular normally keeps the card node alive while waiting for Rust. If it
   * re-created equivalent cards, find them by function name + arguments and
   * claim them in DOM order. Pairing candidates in order also handles two or
   * more identical calls in the same batch without rejecting them as ambiguous.
   */
  function resolveLiveCards(batch, usedCards) {
    const resolved = new Map();
    const unresolved = [];

    for (const entry of batch.entries) {
      if (cardMatchesEntry(entry.liveCard, entry) && !usedCards.has(entry.liveCard)) {
        resolved.set(entry, entry.liveCard);
        usedCards.add(entry.liveCard);
      } else {
        unresolved.push(entry);
      }
    }
    if (unresolved.length === 0) return resolved;

    const candidates = [];
    for (const card of document.querySelectorAll(CARD_SELECTOR)) {
      if (usedCards.has(card) || claimedCards.has(card)) continue;
      if (!card.querySelector(RESPONSE_INPUT_SELECTOR)) continue;
      candidates.push(card);
    }

    for (const entry of unresolved) {
      const replacement = candidates.find(
        (card) => !usedCards.has(card) && !claimedCards.has(card) && cardMatchesEntry(card, entry)
      );
      if (replacement) {
        claimedCards.add(replacement);
        usedCards.add(replacement);
        entry.liveCard = replacement;
        resolved.set(entry, replacement);
      }
    }
    return resolved;
  }

  function activeSubmitButtons() {
    const buttons = [];
    for (const button of document.querySelectorAll(SUBMIT_BUTTON_SELECTOR)) {
      // Only a button that Angular considers enabled may submit the turn.
      if (button.getAttribute('aria-disabled') === 'true') continue;
      if (button.disabled || button.hidden) continue;
      if (button.getClientRects().length === 0) continue;
      let style = null;
      try {
        style = window.getComputedStyle(button);
      } catch (_error) {
        style = null;
      }
      if (style && (style.display === 'none' || style.visibility === 'hidden')) continue;
      buttons.push(button);
    }
    return buttons;
  }

  async function clickOneActiveSendButton(batch) {
    for (let attempt = 1; attempt <= SUBMIT_MAX_ATTEMPTS; attempt += 1) {
      const buttons = activeSubmitButtons();
      if (buttons.length > 0) {
        // Deliberately click exactly one button. The entire batch is submitted
        // by Angular as one function-response turn, preserving thought_signature.
        buttons[0].click();
        log('Clicked one active Send button for batch', batch.id);
        return;
      }
      if (attempt < SUBMIT_MAX_ATTEMPTS) await delay(SUBMIT_RETRY_MS);
    }
    throw new Error(
      'no active Send button (form.input-form button[type="submit"] with aria-disabled != "true") became available'
    );
  }

  async function submitBatchOnce(batch, responsesById) {
    const usedCards = new Set();
    const resolvedCards = resolveLiveCards(batch, usedCards);
    const resolved = [];
    for (const entry of batch.entries) {
      const card = resolvedCards.get(entry);
      if (!card) {
        throw new CardUnavailableError(
          "function call card for '" + entry.name + "' (" + entry.request_id + ') is no longer available'
        );
      }
      const input = card.querySelector(RESPONSE_INPUT_SELECTOR);
      if (!input) {
        throw new CardUnavailableError(
          "response input for '" + entry.name + "' disappeared before filling"
        );
      }
      const response = responsesById.get(entry.request_id);
      const text = JSON.stringify(response);
      if (typeof text !== 'string') {
        throw new Error("could not serialize the response for '" + entry.name + "'");
      }
      resolved.push({ entry, input, text });
    }

    for (const item of resolved) {
      setNativeInputValue(item.input, item.text);
    }

    await delay(SUBMIT_DELAY_MS);
    await clickOneActiveSendButton(batch);
  }

  /**
   * Submission is retried without re-sending the batch to Rust. Tool calls may
   * have side effects, so a transient UI failure must never re-run them.
   * - Missing Send button: keep retrying until Angular enables it or the user
   *   submits the turn manually.
   * - Missing/re-rendered cards: retry for a short grace period, then give up
   *   and unblock polling (for example when the user navigated away).
   */
  async function submitBatchWithRetries(batch, responsesById) {
    let round = 0;
    let cardsUnavailableSince = 0;

    for (;;) {
      round += 1;
      try {
        await submitBatchOnce(batch, responsesById);
        log('Batch', batch.id, 'submitted on attempt', round);
        return true;
      } catch (error) {
        const now = Date.now();
        const message = error && error.message ? error.message : String(error);

        if (error instanceof CardUnavailableError) {
          if (cardsUnavailableSince === 0) cardsUnavailableSince = now;
          if (now - cardsUnavailableSince >= SUBMIT_CARD_GONE_GRACE_MS) {
            warn(
              'Giving up on batch',
              batch.id,
              'because its function-call cards disappeared:',
              message
            );
            return false;
          }
        } else {
          cardsUnavailableSince = 0;
        }

        if (round === 1 || round % SUBMIT_WARNING_INTERVAL === 0) {
          warn(
            'Batch',
            batch.id,
            'submit attempt',
            round,
            'failed; retrying:',
            message
          );
        }
        await delay(SUBMIT_ROUND_DELAY_MS);
      }
    }
  }

  function deliver(payload) {
    if (!payload || typeof payload !== 'object') return;
    const batchId = typeof payload.batch_id === 'string' ? payload.batch_id : '';
    const batch = inflightBatches.get(batchId);
    if (!batch) {
      warn('Received results for an unknown or already completed batch:', batchId);
      return;
    }
    if (!Array.isArray(payload.results)) {
      warn('Ignoring malformed results payload for batch', batchId);
      return;
    }

    const responsesById = new Map();
    for (const item of payload.results) {
      if (!item || typeof item.request_id !== 'string') continue;
      responsesById.set(item.request_id, item.response);
    }

    // Never fill a partial batch: either every call in this turn has a result
    // or Rust has not finished the batch yet.
    const missing = batch.entries.filter((entry) => !responsesById.has(entry.request_id));
    if (missing.length > 0) {
      warn(
        'Batch',
        batchId,
        'is missing',
        missing.length,
        'of',
        batch.entries.length,
        'results; waiting for all responses'
      );
      return;
    }

    inflightBatches.delete(batchId);
    busy = true;
    let submitted = false;
    submitBatchWithRetries(batch, responsesById)
      .then((success) => {
        submitted = success;
      })
      .catch((error) => {
        warn(
          'Unexpected failure in the batch submission loop for',
          batchId + ':',
          error && error.message ? error.message : error
        );
      })
      .finally(() => {
        busy = false;
        if (submitted) armTurnCompletionWatch();
      });
  }

  // -----------------------------------------------------------------------
  // Rust <-> bridge setup configuration
  // -----------------------------------------------------------------------

  function requestConfig() {
    lastConfigRequestAt = Date.now();
    if (!window.ipc || typeof window.ipc.postMessage !== 'function') return;
    try {
      window.ipc.postMessage(JSON.stringify({ type: 'get_config' }));
    } catch (error) {
      warn('Failed to request configuration from Rust:', error);
    }
  }

  function receiveConfig(payload) {
    if (!payload || typeof payload !== 'object') return;
    bridgeConfig = {
      auto_inject_setup: payload.auto_inject_setup !== false,
      system_instructions:
        typeof payload.system_instructions === 'string' ? payload.system_instructions : '',
      function_declarations_json:
        typeof payload.function_declarations_json === 'string'
          ? payload.function_declarations_json
          : '',
    };
    if (Array.isArray(payload.remembered_confirmations)) {
      rememberedConfirmations.clear();
      for (const toolName of payload.remembered_confirmations) {
        if (typeof toolName === 'string' && toolName) rememberedConfirmations.add(toolName);
      }
    }
    autoInjectCompletedForEmptyChat = false;
    autoInjectLastAttemptAt = 0;
    ensureSetupUi();
    log('Received setup configuration from Rust');
    maybeAutoInject();
  }

  // -----------------------------------------------------------------------
  // Generic DOM helpers for the AI Studio setup UI
  // -----------------------------------------------------------------------

  function isVisibleElement(element) {
    if (!element) return false;
    if (element.isConnected === false) return false;
    try {
      return element.getClientRects().length > 0;
    } catch (_error) {
      return true;
    }
  }

  function firstVisible(scope, selectors) {
    for (const selector of selectors) {
      for (const element of scope.querySelectorAll(selector)) {
        if (isVisibleElement(element)) return element;
      }
    }
    return null;
  }

  function isUsableTextarea(element) {
    return Boolean(
      element &&
        element.tagName === 'TEXTAREA' &&
        !element.disabled &&
        !element.readOnly &&
        isVisibleElement(element)
    );
  }

  function findPromptTextarea() {
    return firstVisible(document, PROMPT_TEXTAREA_SELECTORS);
  }

  function isNewEmptyChat() {
    const prompt = findPromptTextarea();
    if (!prompt) return false;
    if (typeof prompt.value === 'string' && prompt.value.trim() !== '') return false;
    if (document.querySelectorAll('ms-chat-turn, .chat-turn-container').length > 0) return false;

    const pathIsNewChat = /(?:^|\/)prompts\/new_chat(?:\/|$)/i.test(location.pathname || '');
    let titledUntitledPrompt = /untitled prompt/i.test(document.title || '');
    if (!titledUntitledPrompt) {
      const titleSelectors = [
        'header input',
        'header textarea',
        'header h1',
        'header h2',
        'header [role="heading"]',
        'ms-prompt-title',
        '[data-test-id*="title" i]',
        'input[aria-label*="title" i]',
        'textarea[aria-label*="title" i]',
        '.prompt-title',
        '[contenteditable="true"]',
      ];
      for (const selector of titleSelectors) {
        for (const element of document.querySelectorAll(selector)) {
          const value =
            typeof element.value === 'string' ? element.value : element.textContent || '';
          if (/untitled prompt/i.test(value)) {
            titledUntitledPrompt = true;
            break;
          }
        }
        if (titledUntitledPrompt) break;
      }
    }
    return pathIsNewChat || titledUntitledPrompt;
  }

  function findSystemInstructionsTextarea(promptTextarea) {
    const excludedPrompt = promptTextarea || findPromptTextarea();
    for (const selector of SYSTEM_INSTRUCTION_SELECTORS) {
      for (const element of document.querySelectorAll(selector)) {
        if (element === excludedPrompt) continue;
        if (isUsableTextarea(element)) return element;
      }
    }

    // Fallback for UI revisions without dedicated aria/placeholder hooks:
    // find a visible label/heading, climb to the nearest ancestor that owns a
    // textarea, and ignore the main prompt textarea.
    const labelSelectors = [
      'label',
      'legend',
      'h1',
      'h2',
      'h3',
      'h4',
      'h5',
      'h6',
      '[role="heading"]',
      '[data-test-id]',
      '.title',
      '.section-title',
      '.mat-expansion-panel-header-title',
      'mat-panel-title',
    ];
    for (const selector of labelSelectors) {
      for (const label of document.querySelectorAll(selector)) {
        if (!isVisibleElement(label)) continue;
        const text = (label.textContent || '').replace(/\s+/g, ' ').trim();
        if (text.length > 90 || !/system instructions/i.test(text)) continue;
        let node = label;
        for (let depth = 0; depth < 7 && node; depth += 1, node = node.parentElement) {
          const candidates = Array.from(node.querySelectorAll('textarea')).filter(
            (element) => element !== excludedPrompt && isUsableTextarea(element)
          );
          if (candidates.length === 0) continue;
          const hinted = candidates.find((element) =>
            /system|instruction|tone|style/i.test(
              (element.getAttribute('aria-label') || '') +
                ' ' +
                (element.getAttribute('placeholder') || '')
            )
          );
          return hinted || candidates[0];
        }
      }
    }
    return null;
  }

  function tryExpandSystemInstructions() {
    for (const element of document.querySelectorAll('[aria-expanded="false"]')) {
      if (!isVisibleElement(element)) continue;
      if (/system instructions/i.test(element.textContent || '')) {
        try {
          element.click();
          return true;
        } catch (_error) {
          return false;
        }
      }
    }
    return false;
  }

  function findContainingDialog(element) {
    if (!element || typeof element.closest !== 'function') return null;
    const dialog = element.closest(
      'mat-dialog-container, mat-mdc-dialog-container, [role="dialog"]'
    );
    return dialog && isVisibleElement(dialog) ? dialog : null;
  }

  function maybeOpenSettingsPanel() {
    const candidates = document.querySelectorAll(
      'button[aria-label], button[title], [role="button"][aria-label], [role="button"][title]'
    );
    for (const button of candidates) {
      if (!isVisibleElement(button)) continue;
      const label = (
        (button.getAttribute('aria-label') || '') +
        ' ' +
        (button.getAttribute('title') || '') +
        ' ' +
        (button.textContent || '')
      )
        .replace(/\s+/g, ' ')
        .trim();
      const expanded = button.getAttribute('aria-expanded');
      const isRunSettings = /run settings/i.test(label);
      const asksToShow = /(show|open)\s+(run\s+)?settings/i.test(label);
      if ((expanded === 'false' && isRunSettings) || (asksToShow && expanded !== 'true')) {
        try {
          button.click();
          return true;
        } catch (_error) {
          return false;
        }
      }
    }
    return false;
  }

  function findFunctionCallingContainer() {
    return firstVisible(document, FUNCTION_CALLING_CONTAINER_SELECTORS);
  }

  function findFunctionEditButton(container) {
    const scope = container || document;
    const explicit =
      (container && container.querySelector('button.edit-function-declarations-button')) ||
      document.querySelector('button.edit-function-declarations-button');
    if (explicit && isVisibleElement(explicit)) return explicit;
    for (const button of scope.querySelectorAll('button')) {
      if (!isVisibleElement(button)) continue;
      const label = (
        (button.getAttribute('aria-label') || '') +
        ' ' +
        (button.textContent || '')
      ).toLowerCase();
      if (/\bedit\b/.test(label) && /function/.test(label)) return button;
    }
    return null;
  }

  function findDeclarationsDialog() {
    const specific = firstVisible(document, ['ms-edit-function-declarations-dialog']);
    if (specific) return specific;
    for (const selector of [
      'mat-dialog-container',
      'mat-mdc-dialog-container',
      '.mat-mdc-dialog-container',
      '[role="dialog"]',
    ]) {
      for (const element of document.querySelectorAll(selector)) {
        if (!isVisibleElement(element)) continue;
        const text = element.textContent || '';
        if (/function declarations/i.test(text) || element.querySelector('textarea')) {
          return element;
        }
      }
    }
    return null;
  }

  function findDeclarationsTextarea(dialog) {
    if (!dialog) return null;
    const selectors = [
      'ms-text-editor textarea',
      'textarea[placeholder*="Tab"]',
      'textarea',
    ];
    for (const selector of selectors) {
      for (const element of dialog.querySelectorAll(selector)) {
        if (isUsableTextarea(element)) return element;
      }
    }
    return null;
  }

  function findSaveButton(dialog) {
    if (!dialog) return null;
    const explicit = firstVisible(dialog, [
      'button[aria-label="Save the current function declarations"]',
      'button[aria-label*="save" i]',
    ]);
    if (explicit) return explicit;
    for (const button of dialog.querySelectorAll('button')) {
      if (!isVisibleElement(button)) continue;
      if ((button.textContent || '').trim().toLowerCase() === 'save') return button;
    }
    return null;
  }

  function findCancelButton(dialog) {
    if (!dialog) return null;
    const explicit = firstVisible(dialog, [
      'button[aria-label="Cancel"]',
      'button[aria-label="Close"]',
      'button[aria-label*="cancel" i]',
      'button[aria-label*="close" i]',
      'button.close-button',
    ]);
    if (explicit) return explicit;
    for (const button of dialog.querySelectorAll('button')) {
      if (!isVisibleElement(button)) continue;
      const text = (button.textContent || '').trim().toLowerCase();
      if (text === 'cancel' || text === 'close') return button;
    }
    return null;
  }

  async function closeDeclarationsDialog(dialog) {
    const button = findCancelButton(dialog || findDeclarationsDialog());
    if (button) {
      try {
        button.click();
      } catch (_error) {
        /* Best-effort cleanup. */
      }
    }
    await waitForCondition(() => !findDeclarationsDialog(), 900, 100);
  }

  async function waitForCondition(predicate, timeoutMs, intervalMs) {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      try {
        const result = predicate();
        if (result) return result;
      } catch (_error) {
        /* The DOM may be changing while Angular re-renders; keep polling. */
      }
      if (Date.now() >= deadline) return null;
      await delay(intervalMs || 100);
    }
  }

  function setNativeTextareaValue(textarea, value) {
    const descriptor = Object.getOwnPropertyDescriptor(
      window.HTMLTextAreaElement.prototype,
      'value'
    );
    try {
      textarea.focus();
    } catch (_error) {
      /* Focusing is best-effort; Angular still receives the events. */
    }
    if (descriptor && typeof descriptor.set === 'function') {
      descriptor.set.call(textarea, value);
    } else {
      textarea.value = value;
    }
    textarea.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    textarea.dispatchEvent(new Event('change', { bubbles: true }));
  }

  async function applySystemInstructions(text) {
    const prompt = findPromptTextarea();
    let textarea = findSystemInstructionsTextarea(prompt);
    if (!textarea) {
      // Current AI Studio renders System instructions as a card/button; its
      // textarea only exists after opening the editor dialog.
      const trigger = firstVisible(document, SYSTEM_INSTRUCTION_TRIGGER_SELECTORS);
      if (trigger) {
        log('Opening the System instructions editor from its card.');
        try {
          trigger.click();
        } catch (_error) {
          /* Fall through to the other discovery strategies. */
        }
        textarea = await waitForCondition(
          () => findSystemInstructionsTextarea(findPromptTextarea()),
          2200,
          100
        );
        if (!textarea) {
          warn('The System instructions editor did not expose a textarea.', {
            trigger: (trigger.tagName || '') + '.' + String(trigger.className || '').split(/\s+/).slice(0, 2).join('.'),
            dialogs: document.querySelectorAll(
              'mat-dialog-container, mat-mdc-dialog-container, [role="dialog"]'
            ).length,
            textareas: Array.from(document.querySelectorAll('textarea'))
              .slice(0, 8)
              .map((element) => ({
                aria: (element.getAttribute('aria-label') || '').slice(0, 80),
                visible: isVisibleElement(element),
              })),
          });
        }
      } else {
        warn('System instructions textarea is absent and its card trigger was not found.');
      }
    }
    if (!textarea) {
      const expanded = tryExpandSystemInstructions();
      if (expanded) {
        textarea = await waitForCondition(
          () => findSystemInstructionsTextarea(findPromptTextarea()),
          1200,
          100
        );
      }
    }
    if (!textarea) {
      if (maybeOpenSettingsPanel()) {
        await delay(300);
        tryExpandSystemInstructions();
        textarea = await waitForCondition(
          () => findSystemInstructionsTextarea(findPromptTextarea()),
          1600,
          100
        );
      }
    }
    if (!textarea) {
      warn('Could not find the System instructions textarea.');
      return false;
    }

    setNativeTextareaValue(textarea, text);
    await delay(80);

    const dialog = findContainingDialog(textarea);
    if (dialog) {
      const closeButton = findCancelButton(dialog);
      if (!closeButton) {
        warn('System instructions dialog opened, but its close button was not found.');
        return false;
      }
      closeButton.click();
      const closed = await waitForCondition(
        () => !dialog.isConnected || !isVisibleElement(dialog),
        2200,
        100
      );
      if (!closed) {
        warn('System instructions dialog did not close.');
        return false;
      }
      await delay(120);
    }

    log('Applied System instructions.');
    return true;
  }

  async function applyFunctionDeclarations(json) {
    try {
      JSON.parse(json);
    } catch (error) {
      warn('Refusing to inject invalid Function Declarations JSON:', error);
      return false;
    }

    let container = findFunctionCallingContainer();
    if (!container) {
      if (maybeOpenSettingsPanel()) await delay(300);
      container = await waitForCondition(findFunctionCallingContainer, 1600, 100);
    }
    if (!container) {
      warn('Could not find the Function calling settings container.');
      return false;
    }

    const toggle =
      container.querySelector('button[role="switch"]') ||
      (container.closest('mat-slide-toggle')
        ? container.closest('mat-slide-toggle').querySelector('button[role="switch"]')
        : null);
    if (toggle && toggle.getAttribute('aria-checked') !== 'true') {
      if (toggle.disabled) {
        warn('Function calling toggle is disabled.');
        return false;
      }
      toggle.click();
      await delay(350);
      container = findFunctionCallingContainer() || container;
    }

    let editButton = findFunctionEditButton(container);
    if (!editButton) {
      editButton = await waitForCondition(
        () => findFunctionEditButton(findFunctionCallingContainer()),
        2500,
        100
      );
    }
    if (!editButton) {
      warn('Could not find the Function calling Edit button.');
      return false;
    }
    if (editButton.disabled) {
      await waitForCondition(() => !editButton.disabled, 1500, 100);
    }
    if (editButton.disabled) {
      warn('Function calling Edit button stayed disabled.');
      return false;
    }

    editButton.click();
    let dialog = await waitForCondition(findDeclarationsDialog, 3000, 100);
    if (!dialog) {
      warn('Function declarations dialog did not open.');
      return false;
    }

    try {
      const codeTab = Array.from(dialog.querySelectorAll('button[role="tab"]')).find((tab) =>
        /code editor/i.test(tab.textContent || '')
      );
      if (codeTab && codeTab.getAttribute('aria-selected') !== 'true') {
        codeTab.click();
        await delay(180);
      }

      const textarea = await waitForCondition(() => findDeclarationsTextarea(dialog), 1600, 100);
      if (!textarea) {
        warn('Could not find the Function declarations editor textarea.');
        await closeDeclarationsDialog(dialog);
        return false;
      }

      setNativeTextareaValue(textarea, json);
      await delay(180);

      const saveButton = await waitForCondition(() => {
        const currentDialog = dialog.isConnected ? dialog : findDeclarationsDialog();
        return currentDialog ? findSaveButton(currentDialog) : null;
      }, 1600, 100);
      if (!saveButton) {
        warn('Could not find the Save button in the Function declarations dialog.');
        await closeDeclarationsDialog(dialog);
        return false;
      }
      if (saveButton.disabled) {
        await waitForCondition(() => !saveButton.disabled, 1200, 100);
      }
      if (saveButton.disabled) {
        warn('Save button stayed disabled after inserting the declarations.');
        await closeDeclarationsDialog(dialog);
        return false;
      }

      saveButton.click();
      const closed = await waitForCondition(() => !findDeclarationsDialog(), 3000, 100);
      if (!closed) {
        warn('Function declarations dialog did not close after Save.');
        await closeDeclarationsDialog(dialog);
        return false;
      }
      await delay(180);
      log('Applied Function declarations.');
      return true;
    } catch (error) {
      warn('Failed while applying Function declarations:', error);
      await closeDeclarationsDialog(dialog);
      return false;
    }
  }

  function applySetup(reason) {
    if (setupApplyPromise) return setupApplyPromise;
    setupApplyPromise = (async () => {
      const config = bridgeConfig;
      if (!config) return { systemOk: false, functionsOk: false };

      log('Applying AI Studio setup (' + reason + ').');
      const prompt = findPromptTextarea();
      if (!findSystemInstructionsTextarea(prompt) && !findFunctionCallingContainer()) {
        if (maybeOpenSettingsPanel()) await delay(300);
      }

      let systemOk = false;
      let functionsOk = false;
      try {
        systemOk = await applySystemInstructions(config.system_instructions);
      } catch (error) {
        warn('System instructions injection failed:', error);
      }
      try {
        functionsOk = await applyFunctionDeclarations(config.function_declarations_json);
      } catch (error) {
        warn('Function declarations injection failed:', error);
      }
      log('Setup injection result:', { systemOk, functionsOk });
      return { systemOk, functionsOk };
    })().finally(() => {
      setupApplyPromise = null;
    });
    return setupApplyPromise;
  }

  function maybeAutoInject() {
    if (!bridgeConfig || !bridgeConfig.auto_inject_setup) return undefined;
    if (!isNewEmptyChat()) {
      autoInjectCompletedForEmptyChat = false;
      return undefined;
    }
    if (autoInjectCompletedForEmptyChat || autoInjectInFlight) return undefined;
    if (busy || inflightBatches.size > 0) return undefined;
    const now = Date.now();
    if (now - autoInjectLastAttemptAt < AUTO_INJECT_RETRY_MS) return undefined;

    autoInjectLastAttemptAt = now;
    autoInjectInFlight = true;
    const attempt = applySetup('auto')
      .then((result) => {
        if (result.systemOk && result.functionsOk) {
          autoInjectCompletedForEmptyChat = true;
          log('Auto-injected System instructions and Function declarations for the new chat.');
        } else {
          warn('Auto-injection incomplete; will retry while this empty chat remains open.');
        }
      })
      .catch((error) => {
        warn('Auto-injection failed:', error);
      })
      .finally(() => {
        autoInjectInFlight = false;
      });
    return attempt;
  }

  // -----------------------------------------------------------------------
  // In-app confirmations with diff previews
  // -----------------------------------------------------------------------

  function normalizeConfirmationRequest(raw) {
    if (!raw || typeof raw !== 'object') return null;
    const hasId =
      (typeof raw.id === 'number' && Number.isFinite(raw.id)) ||
      (typeof raw.id === 'string' && raw.id.length > 0);
    if (!hasId) return null;
    if (typeof raw.tool_name !== 'string' || !raw.tool_name.trim()) return null;

    const actionBadge =
      typeof raw.action_badge === 'string' && raw.action_badge.trim()
        ? raw.action_badge.trim().toUpperCase().slice(0, 32)
        : 'ACTION';
    const summary = (typeof raw.summary === 'string' ? raw.summary : '').trim();
    const details = (typeof raw.details === 'string' ? raw.details : '').trim();
    return {
      id: raw.id,
      tool_name: raw.tool_name.trim().slice(0, 128),
      action_badge: actionBadge,
      summary: (summary || raw.tool_name.trim()).slice(0, 4096),
      details: details.slice(0, 4096),
      diff_preview: typeof raw.diff_preview === 'string' ? raw.diff_preview : null,
    };
  }

  function confirmationIdExists(id) {
    if (activeConfirmation && activeConfirmation.id === id) return true;
    return confirmationQueue.some((pending) => pending.id === id);
  }

  function ensureConfirmationStyle() {
    if (document.getElementById(CONFIRM_STYLE_ID)) return;
    const style = document.createElement('style');
    style.id = CONFIRM_STYLE_ID;
    style.textContent = `
      #${CONFIRM_HOST_ID} {
        width: 100%;
        max-width: 760px;
        margin: 0 auto 10px;
        box-sizing: border-box;
        font-family: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
      }
      #${CONFIRM_HOST_ID}.aistudio-agent-confirm-host-floating {
        position: fixed !important;
        left: 50% !important;
        bottom: 160px !important;
        transform: translateX(-50%) !important;
        z-index: 2147483645 !important;
        width: min(760px, calc(100vw - 32px)) !important;
      }
      #${CONFIRM_CARD_ID} {
        background: #1e1f20;
        border: 1px solid #333537;
        border-radius: 12px;
        color: #e3e3e3;
        box-shadow: 0 10px 30px rgba(0, 0, 0, 0.45);
        overflow: hidden;
        font-size: 13px;
        line-height: 1.4;
      }
      .aistudio-agent-confirm-header {
        display: flex;
        align-items: center;
        gap: 8px;
        padding: 10px 12px 8px;
      }
      #${CONFIRM_BADGE_ID} {
        display: inline-flex;
        align-items: center;
        flex: 0 0 auto;
        padding: 4px 6px;
        border-radius: 6px;
        font: 700 10px/1 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
        letter-spacing: 0.06em;
        color: #c4c7c5;
        background: rgba(255, 255, 255, 0.08);
      }
      #${CONFIRM_TOOL_ID} {
        flex: 0 0 auto;
        color: #e8eaed;
        font: 600 12px/1.2 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
      }
      #${CONFIRM_SUMMARY_ID} {
        flex: 1 1 auto;
        min-width: 0;
        overflow: hidden;
        text-overflow: ellipsis;
        white-space: nowrap;
        color: #c4c7c5;
        font: 12px/1.2 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
      }
      #${CONFIRM_COPY_ID} {
        appearance: none;
        flex: 0 0 auto;
        border: 1px solid #3c4043;
        border-radius: 7px;
        background: #26282a;
        color: #c4c7c5;
        font: 600 11px/1.2 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
        padding: 5px 8px;
        cursor: pointer;
        white-space: nowrap;
      }
      #${CONFIRM_COPY_ID}:hover {
        background: #333537;
        color: #f1f3f4;
      }
      #${CONFIRM_DETAILS_ID} {
        padding: 0 12px 8px;
        color: #bdc1c6;
        font-size: 12px;
        overflow-wrap: anywhere;
      }
      #${CONFIRM_DIFF_ID} {
        margin: 0 12px 8px;
        max-height: 220px;
        overflow-y: auto;
        overflow-x: auto;
        background: #17181a;
        border: 1px solid #2b2d31;
        border-radius: 8px;
        padding: 6px 0;
        font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace;
        font-size: 12px;
        line-height: 1.45;
      }
      .aistudio-agent-confirm-diff-line {
        display: block;
        padding: 1px 10px;
        white-space: pre;
        min-width: max-content;
        color: #c4c7c5;
      }
      .aistudio-agent-confirm-diff-add {
        background: rgba(76, 175, 80, 0.16);
        color: #81c995;
      }
      .aistudio-agent-confirm-diff-del {
        background: rgba(244, 67, 54, 0.16);
        color: #f28b82;
      }
      .aistudio-agent-confirm-diff-hunk {
        color: #8ab4f8;
      }
      .aistudio-agent-confirm-diff-meta {
        color: #9aa0a6;
        font-style: italic;
      }
      #${CONFIRM_NOTE_ID} {
        padding: 0 12px 9px;
        color: #9aa0a6;
        font-size: 11px;
      }
      .aistudio-agent-confirm-footer {
        display: flex;
        align-items: center;
        flex-wrap: wrap;
        gap: 8px;
        padding: 10px 12px;
        border-top: 1px solid #333537;
        background: #1a1b1c;
      }
      .aistudio-agent-confirm-remember {
        display: flex;
        align-items: center;
        gap: 6px;
        margin-right: auto;
        color: #c4c7c5;
        font-size: 12px;
        cursor: pointer;
        user-select: none;
      }
      .aistudio-agent-confirm-remember input {
        margin: 0;
        accent-color: #8ab4f8;
      }
      .aistudio-agent-confirm-button {
        appearance: none;
        border: 1px solid transparent;
        border-radius: 8px;
        padding: 8px 14px;
        font: 600 12px/1.2 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
        cursor: pointer;
      }
      #${CONFIRM_ACCEPT_ID} {
        background: #e8eaed;
        color: #202124;
      }
      #${CONFIRM_ACCEPT_ID}:hover {
        background: #ffffff;
      }
      #${CONFIRM_DENY_ID} {
        background: #2b2d31;
        color: #e8eaed;
        border-color: #484b4e;
      }
      #${CONFIRM_DENY_ID}:hover {
        background: #3a3c3f;
      }
    `;
    const parent = document.head || document.body;
    if (parent) parent.appendChild(style);
  }

  function onConfirmationKeydown(event) {
    const confirmation = activeConfirmation;
    if (!confirmation) return;
    if (event.isComposing || event.repeat) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      if (typeof event.stopImmediatePropagation === 'function') {
        event.stopImmediatePropagation();
      }
      resolveActiveConfirmation(false, false, confirmation);
      return;
    }
    if (event.key !== 'Enter') return;
    if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return;
    if (confirmationFocusIsInMainPrompt()) return;
    event.preventDefault();
    event.stopPropagation();
    if (typeof event.stopImmediatePropagation === 'function') {
      event.stopImmediatePropagation();
    }
    resolveActiveConfirmation(true, confirmationRememberChecked(), confirmation);
  }

  function ensureConfirmationUi() {
    ensureConfirmationStyle();
    if (!confirmationUiInstalled) {
      confirmationUiInstalled = true;
      document.addEventListener('keydown', onConfirmationKeydown, true);
    }
  }

  function confirmationFocusIsInMainPrompt() {
    const active = document.activeElement;
    if (!active) return false;
    const prompt = findPromptTextarea();
    if (prompt && active === prompt) return true;
    if (typeof active.closest === 'function') {
      try {
        if (active.closest(PROMPT_COMPOSER_SELECTORS.join(', '))) return true;
      } catch (_error) {
        /* Ignore elements without selector support. */
      }
    }
    return false;
  }

  function confirmationRememberChecked() {
    const checkbox = document.getElementById(CONFIRM_REMEMBER_ID);
    return Boolean(checkbox && checkbox.checked);
  }

  function createConfirmationElement(tagName, className, text) {
    const element = document.createElement(tagName);
    if (className) element.className = className;
    if (text !== undefined) element.textContent = text;
    return element;
  }

  function findPromptComposer() {
    for (const selector of PROMPT_COMPOSER_SELECTORS) {
      for (const element of document.querySelectorAll(selector)) {
        if (isVisibleElement(element)) return element;
      }
    }
    return null;
  }

  function createConfirmationHost() {
    const host = document.createElement('div');
    host.id = CONFIRM_HOST_ID;
    host.className = 'aistudio-agent-confirm-host';

    const composer = findPromptComposer();
    const parent = composer && composer.parentElement;
    if (composer && parent && typeof parent.insertBefore === 'function') {
      parent.insertBefore(host, composer);
      host.style.width = '100%';
      host.style.maxWidth = '760px';
      host.style.margin = '0 auto 10px';
      host.style.boxSizing = 'border-box';
      log('Mounted confirmation card above the prompt composer.');
    } else if (document.body) {
      host.className += ' aistudio-agent-confirm-host-floating';
      host.style.position = 'fixed';
      host.style.left = '50%';
      host.style.bottom = '160px';
      host.style.transform = 'translateX(-50%)';
      host.style.zIndex = '2147483645';
      host.style.width = 'min(760px, calc(100vw - 32px))';
      document.body.appendChild(host);
      log('Mounted confirmation card as a floating fallback.');
    } else {
      warn('Cannot mount confirmation card: document body is unavailable.');
      return null;
    }
    return host;
  }

  function removeConfirmationHost() {
    const host = document.getElementById(CONFIRM_HOST_ID);
    if (!host) return;
    if (typeof host.remove === 'function') {
      host.remove();
    } else if (host.parentElement && typeof host.parentElement.removeChild === 'function') {
      host.parentElement.removeChild(host);
    }
  }

  function appendDiffPreview(card, diffPreview) {
    if (typeof diffPreview !== 'string' || !diffPreview) return;
    const lines = diffPreview.replace(/\r\n/g, '\n').split('\n');
    if (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();
    if (lines.length === 0) return;

    const diff = createConfirmationElement('div', '', '');
    diff.id = CONFIRM_DIFF_ID;
    const baseClass = 'aistudio-agent-confirm-diff-line';
    for (const line of lines) {
      let className = baseClass;
      if (line.startsWith('@@')) {
        className += ' aistudio-agent-confirm-diff-hunk';
      } else if (line.startsWith('+++') || line.startsWith('---')) {
        className += ' aistudio-agent-confirm-diff-hunk';
      } else if (line.startsWith('+')) {
        className += ' aistudio-agent-confirm-diff-add';
      } else if (line.startsWith('-')) {
        className += ' aistudio-agent-confirm-diff-del';
      } else if (line.trim() === '... truncated ...') {
        className += ' aistudio-agent-confirm-diff-meta';
      }
      diff.appendChild(createConfirmationElement('div', className, line));
    }
    card.appendChild(diff);
  }

  async function writeClipboardText(text) {
    const navigatorObject = window.navigator;
    if (
      navigatorObject &&
      navigatorObject.clipboard &&
      typeof navigatorObject.clipboard.writeText === 'function'
    ) {
      try {
        await navigatorObject.clipboard.writeText(text);
        return true;
      } catch (_error) {
        /* Fall through to the selection-based fallback. */
      }
    }
    if (!document.body) return false;
    const fallback = document.createElement('textarea');
    fallback.value = text;
    fallback.style.position = 'fixed';
    fallback.style.opacity = '0';
    document.body.appendChild(fallback);
    try {
      fallback.focus();
      if (typeof fallback.select === 'function') fallback.select();
      return Boolean(document.execCommand && document.execCommand('copy'));
    } catch (_error) {
      return false;
    } finally {
      if (typeof fallback.remove === 'function') fallback.remove();
    }
  }

  function copyConfirmationSummary(confirmation, button) {
    const text = confirmation.summary || confirmation.tool_name;
    writeClipboardText(text)
      .then((copied) => {
        if (!copied) {
          warn('Could not copy confirmation summary.');
          return;
        }
        button.textContent = 'Copied';
        setTimeout(() => {
          if (button.isConnected !== false) button.textContent = 'Copy';
        }, 1600);
      })
      .catch((error) => warn('Could not copy confirmation summary:', error));
  }

  function sendConfirmResult(confirmation, allow, remember) {
    if (!window.ipc || typeof window.ipc.postMessage !== 'function') {
      warn('Cannot send confirmation result: IPC bridge is unavailable.');
      return;
    }
    try {
      window.ipc.postMessage(
        JSON.stringify({
          type: 'confirm_result',
          id: confirmation.id,
          allow: Boolean(allow),
          remember: Boolean(remember),
        })
      );
    } catch (error) {
      warn('Failed to send confirmation result:', error);
    }
  }

  function updateRememberedResetButton() {
    const button = document.getElementById(CONFIRM_RESET_ID);
    if (!button) return;
    const count = rememberedConfirmations.size;
    button.style.display = count > 0 ? 'inline-flex' : 'none';
    button.textContent = count > 0 ? `Reset remembered (${count})` : 'Reset remembered';
    button.title =
      count > 0
        ? 'Clear tools remembered for this session (not saved to config.json)'
        : 'No tools remembered for this session';
  }

  function rememberConfirmation(toolName) {
    if (!toolName) return;
    if (rememberedConfirmations.has(toolName)) return;
    rememberedConfirmations.add(toolName);
    updateRememberedResetButton();
    log('Remembered confirmation permission for', toolName, 'for this session.');
  }

  function clearRememberedSessionConfirmations() {
    if (rememberedConfirmations.size === 0) return;
    rememberedConfirmations.clear();
    updateRememberedResetButton();
    if (window.ipc && typeof window.ipc.postMessage === 'function') {
      try {
        window.ipc.postMessage(JSON.stringify({ type: 'clear_remembered_confirmations' }));
      } catch (error) {
        warn('Failed to clear remembered confirmations in Rust:', error);
      }
    }
    log('Cleared remembered confirmation permissions for this session.');
  }

  function showNextConfirmation() {
    if (activeConfirmation) return;
    if (confirmationQueue.length === 0) {
      removeConfirmationHost();
      return;
    }
    activeConfirmation = confirmationQueue.shift();
    renderConfirmationCard(activeConfirmation);
  }

  function renderConfirmationCard(confirmation) {
    removeConfirmationHost();
    const host = createConfirmationHost();
    if (!host) return;

    const card = createConfirmationElement('div', '', '');
    card.id = CONFIRM_CARD_ID;
    card.setAttribute('role', 'region');
    card.setAttribute('aria-label', 'Tool action confirmation');

    const header = createConfirmationElement('div', 'aistudio-agent-confirm-header', '');
    const badge = createConfirmationElement(
      'span',
      'aistudio-agent-confirm-badge',
      confirmation.action_badge
    );
    badge.id = CONFIRM_BADGE_ID;
    const badgeColors =
      CONFIRM_BADGE_COLORS[confirmation.action_badge] || {
        fg: '#c4c7c5',
        bg: 'rgba(255, 255, 255, 0.08)',
      };
    badge.style.color = badgeColors.fg;
    badge.style.background = badgeColors.bg;

    const tool = createConfirmationElement(
      'span',
      'aistudio-agent-confirm-tool',
      confirmation.tool_name
    );
    tool.id = CONFIRM_TOOL_ID;

    const summary = createConfirmationElement(
      'span',
      'aistudio-agent-confirm-summary',
      confirmation.summary
    );
    summary.id = CONFIRM_SUMMARY_ID;
    summary.title = confirmation.summary;

    const copyButton = createConfirmationElement('button', '', 'Copy');
    copyButton.type = 'button';
    copyButton.id = CONFIRM_COPY_ID;
    copyButton.title = 'Copy the path or command';
    copyButton.addEventListener('click', (event) => {
      if (event && typeof event.preventDefault === 'function') event.preventDefault();
      if (event && typeof event.stopPropagation === 'function') event.stopPropagation();
      copyConfirmationSummary(confirmation, copyButton);
    });

    header.appendChild(badge);
    header.appendChild(tool);
    header.appendChild(summary);
    header.appendChild(copyButton);
    card.appendChild(header);

    if (confirmation.details) {
      const details = createConfirmationElement(
        'div',
        'aistudio-agent-confirm-details',
        confirmation.details
      );
      details.id = CONFIRM_DETAILS_ID;
      card.appendChild(details);
    }

    appendDiffPreview(card, confirmation.diff_preview);

    const note = createConfirmationElement(
      'div',
      '',
      'Write/shell actions modify your local workspace.'
    );
    note.id = CONFIRM_NOTE_ID;
    card.appendChild(note);

    const footer = createConfirmationElement('div', 'aistudio-agent-confirm-footer', '');
    const rememberLabel = createConfirmationElement(
      'label',
      'aistudio-agent-confirm-remember',
      ''
    );
    const remember = document.createElement('input');
    remember.type = 'checkbox';
    remember.id = CONFIRM_REMEMBER_ID;
    remember.checked = false;
    rememberLabel.appendChild(remember);
    rememberLabel.appendChild(
      createConfirmationElement('span', '', 'Remember for this session')
    );

    const denyButton = createConfirmationElement(
      'button',
      'aistudio-agent-confirm-button',
      'Deny'
    );
    denyButton.type = 'button';
    denyButton.id = CONFIRM_DENY_ID;
    denyButton.addEventListener('click', (event) => {
      if (event && typeof event.preventDefault === 'function') event.preventDefault();
      if (event && typeof event.stopPropagation === 'function') event.stopPropagation();
      resolveActiveConfirmation(false, false, confirmation);
    });

    const acceptButton = createConfirmationElement(
      'button',
      'aistudio-agent-confirm-button',
      'Confirm'
    );
    acceptButton.type = 'button';
    acceptButton.id = CONFIRM_ACCEPT_ID;
    acceptButton.addEventListener('click', (event) => {
      if (event && typeof event.preventDefault === 'function') event.preventDefault();
      if (event && typeof event.stopPropagation === 'function') event.stopPropagation();
      resolveActiveConfirmation(true, confirmationRememberChecked(), confirmation);
    });

    footer.appendChild(rememberLabel);
    footer.appendChild(denyButton);
    footer.appendChild(acceptButton);
    card.appendChild(footer);

    host.appendChild(card);
  }

  function resolveActiveConfirmation(allow, remember, expected) {
    const confirmation = activeConfirmation;
    if (!confirmation) return;
    if (expected && confirmation !== expected) return;

    activeConfirmation = null;
    removeConfirmationHost();

    const shouldRemember = Boolean(allow && remember);
    if (shouldRemember) rememberConfirmation(confirmation.tool_name);
    sendConfirmResult(confirmation, allow, shouldRemember);

    if (shouldRemember) {
      const remaining = [];
      const autoApproved = [];
      for (const queued of confirmationQueue.splice(0)) {
        if (queued.tool_name === confirmation.tool_name) autoApproved.push(queued);
        else remaining.push(queued);
      }
      confirmationQueue.push(...remaining);
      for (const queued of autoApproved) {
        log('Auto-approved queued confirmation for remembered tool', queued.tool_name);
        sendConfirmResult(queued, true, true);
      }
    }

    showNextConfirmation();
  }

  function requestConfirm(raw) {
    const confirmation = normalizeConfirmationRequest(raw);
    if (!confirmation) {
      warn('Ignoring malformed confirmation request from Rust.');
      return;
    }
    if (confirmationIdExists(confirmation.id)) {
      warn('Ignoring duplicate confirmation request:', confirmation.id);
      return;
    }

    ensureSetupUi();
    ensureConfirmationUi();

    if (rememberedConfirmations.has(confirmation.tool_name)) {
      log('Auto-approving remembered confirmation for', confirmation.tool_name);
      sendConfirmResult(confirmation, true, true);
      return;
    }

    confirmationQueue.push(confirmation);
    log(
      'Confirmation requested:',
      confirmation.action_badge,
      confirmation.tool_name,
      confirmation.summary
    );
    showNextConfirmation();
  }

  // -----------------------------------------------------------------------
  // Manual re-apply button and Ctrl+Shift+I shortcut
  // -----------------------------------------------------------------------

  async function runManualSetup() {
    if (!bridgeConfig) {
      warn('Setup configuration is not loaded yet.');
      return;
    }
    const button = document.getElementById(SETUP_BUTTON_ID);
    if (button) {
      button.disabled = true;
      button.textContent = 'Applying AI setup…';
    }
    try {
      const result = await applySetup('manual');
      autoInjectCompletedForEmptyChat = true;
      autoInjectLastAttemptAt = Date.now();
      if (result.systemOk && result.functionsOk) {
        if (button) button.textContent = 'AI setup applied';
        log('Manual AI Studio setup injection completed.');
      } else {
        if (button) button.textContent = 'Re-apply AI setup';
        warn('Manual setup injection was incomplete:', result);
      }
      if (button) {
        button.disabled = false;
        setTimeout(() => {
          if (button.isConnected) button.textContent = 'Re-apply AI setup';
        }, 2400);
      }
    } catch (error) {
      warn('Manual setup injection failed:', error);
      if (button) {
        button.disabled = false;
        button.textContent = 'Re-apply AI setup';
      }
    }
  }

  function onSetupHotkey(event) {
    if (
      (event.ctrlKey || event.metaKey) &&
      event.shiftKey &&
      typeof event.key === 'string' &&
      event.key.toLowerCase() === 'i'
    ) {
      event.preventDefault();
      if (typeof event.stopImmediatePropagation === 'function') {
        event.stopImmediatePropagation();
      }
      runManualSetup();
    }
  }

  function installNewChatListener() {
    if (newChatListenerInstalled) return;
    newChatListenerInstalled = true;
    document.addEventListener(
      'click',
      (event) => {
        const target = event.target;
        if (!target || typeof target.closest !== 'function') return;
        const button = target.closest('button, [role="button"], a');
        if (!button) return;
        const label = (
          (button.getAttribute('aria-label') || '') +
          ' ' +
          (button.textContent || '')
        ).toLowerCase();
        const isNewChat =
          /\bnew chat\b/.test(label) ||
          (typeof button.matches === 'function' &&
            button.matches('button[data-test-clear="outside"]'));
        if (!isNewChat) return;
        autoInjectCompletedForEmptyChat = false;
        autoInjectLastAttemptAt = 0;
        setTimeout(() => {
          if (bridgeConfig && bridgeConfig.auto_inject_setup) maybeAutoInject();
        }, 600);
      },
      true
    );
  }

  function ensureSetupUi() {
    if (!document.body) {
      document.addEventListener('DOMContentLoaded', ensureSetupUi, { once: true });
      return;
    }
    installNewChatListener();

    if (!document.getElementById(SETUP_STYLE_ID)) {
      const style = document.createElement('style');
      style.id = SETUP_STYLE_ID;
      style.textContent = `
        #${SETUP_BUTTON_ID} {
          position: fixed !important;
          right: 18px !important;
          bottom: 18px !important;
          z-index: 2147483646 !important;
          display: inline-flex;
          align-items: center;
          gap: 6px;
          padding: 7px 11px;
          border-radius: 999px;
          border: 1px solid rgba(126, 166, 255, 0.42);
          background: rgba(15, 20, 30, 0.88);
          color: #dce9ff;
          font: 600 12px/1.2 system-ui, -apple-system, "Segoe UI", sans-serif;
          box-shadow: 0 8px 26px rgba(0, 0, 0, 0.34);
          opacity: 0.58;
          cursor: pointer;
          transition: opacity 120ms ease, background 120ms ease;
        }
        #${SETUP_BUTTON_ID}:hover {
          opacity: 1;
          background: rgba(24, 34, 52, 0.97);
        }
        #${SETUP_BUTTON_ID}:disabled {
          opacity: 0.38;
          cursor: wait;
        }
        #${CONFIRM_RESET_ID} {
          position: fixed !important;
          right: 18px !important;
          bottom: 58px !important;
          z-index: 2147483646 !important;
          display: none;
          align-items: center;
          gap: 6px;
          padding: 6px 10px;
          border-radius: 999px;
          border: 1px solid rgba(255, 193, 7, 0.38);
          background: rgba(38, 28, 10, 0.9);
          color: #ffe7a3;
          font: 600 11px/1.2 system-ui, -apple-system, "Segoe UI", sans-serif;
          box-shadow: 0 8px 26px rgba(0, 0, 0, 0.34);
          opacity: 0.82;
          cursor: pointer;
        }
        #${CONFIRM_RESET_ID}:hover {
          opacity: 1;
          background: rgba(52, 38, 12, 0.97);
        }
      `;
      (document.head || document.body).appendChild(style);
    }

    if (!document.getElementById(SETUP_BUTTON_ID)) {
      const button = document.createElement('button');
      button.id = SETUP_BUTTON_ID;
      button.type = 'button';
      button.textContent = 'Re-apply AI setup';
      button.title =
        'Re-apply System instructions and Function declarations (Ctrl+Shift+I)';
      button.setAttribute(
        'aria-label',
        'Re-apply System instructions and Function declarations'
      );
      button.addEventListener('click', (event) => {
        event.preventDefault();
        event.stopPropagation();
        runManualSetup();
      });
      document.body.appendChild(button);
    }

    if (!document.getElementById(CONFIRM_RESET_ID)) {
      const resetButton = document.createElement('button');
      resetButton.id = CONFIRM_RESET_ID;
      resetButton.type = 'button';
      resetButton.textContent = 'Reset remembered';
      resetButton.title = 'No tools remembered for this session';
      resetButton.style.display = 'none';
      resetButton.setAttribute(
        'aria-label',
        'Clear tools remembered for this session'
      );
      resetButton.addEventListener('click', (event) => {
        event.preventDefault();
        event.stopPropagation();
        clearRememberedSessionConfirmations();
      });
      document.body.appendChild(resetButton);
    }
    updateRememberedResetButton();

    if (!setupUiMounted) {
      setupUiMounted = true;
      document.addEventListener('keydown', onSetupHotkey, true);
    }
  }

  // -----------------------------------------------------------------------
  // Turn completion signal (used by Rust for taskbar/dock notifications)
  // -----------------------------------------------------------------------

  function isGenerating() {
    for (const selector of GENERATING_SELECTORS) {
      for (const element of document.querySelectorAll(selector)) {
        if (isVisibleElement(element)) return true;
      }
    }
    // The main composer button is the most reliable indicator: its label is
    // "Run" while idle and changes to "Stop" while a response is streaming.
    // The text often includes extra shortcut/icon text, so match the word.
    for (const selector of RUN_BUTTON_SELECTORS) {
      for (const element of document.querySelectorAll(selector)) {
        if (!isVisibleElement(element)) continue;
        const label = (
          (element.getAttribute('aria-label') || '') +
          ' ' +
          (element.textContent || '')
        )
          .replace(/\s+/g, ' ')
          .trim()
          .toLowerCase();
        if (/\bstop\b/.test(label)) return true;
      }
    }
    for (const button of document.querySelectorAll('button')) {
      if (!isVisibleElement(button)) continue;
      const label = (button.getAttribute('aria-label') || button.textContent || '')
        .trim()
        .toLowerCase();
      if (label === 'stop' || label === 'stop run' || label === 'stop response') return true;
    }
    return false;
  }

  function postTurnCompleted() {
    if (!window.ipc || typeof window.ipc.postMessage !== 'function') return;
    try {
      window.ipc.postMessage(JSON.stringify({ type: 'turn_completed' }));
      log('Agent turn completed.');
    } catch (error) {
      warn('Failed to post turn_completed:', error);
    }
  }

  function postTurnCompletionTimeout() {
    if (!window.ipc || typeof window.ipc.postMessage !== 'function') return;
    try {
      window.ipc.postMessage(JSON.stringify({ type: 'turn_completion_timeout' }));
    } catch (_error) {
      /* Diagnostics must never break the bridge. */
    }
  }

  async function watchTurnCompletion(cycle) {
    const startedAt = Date.now();
    let sawGenerating = false;
    let observer = null;

    // Minimized Chromium WebViews can throttle timers heavily. DOM mutations
    // from the streaming response still occur, so an observer catches the
    // Run -> Stop transition even if a polling tick is delayed.
    if (typeof MutationObserver === 'function') {
      const target = document.documentElement || document.body;
      if (target) {
        try {
          observer = new MutationObserver(() => {
            if (sawGenerating) return;
            try {
              if (isGenerating()) sawGenerating = true;
            } catch (_error) {
              /* The polling loop remains as a fallback. */
            }
          });
          observer.observe(target, {
            childList: true,
            subtree: true,
            characterData: true,
            attributes: true,
            attributeFilter: ['class', 'aria-label', 'aria-disabled', 'disabled'],
          });
        } catch (_error) {
          observer = null;
        }
      }
    }

    try {
      for (;;) {
        if (cycle !== completionCycle) return;
        if (busy || inflightBatches.size > 0) return;
        if (collectPendingCards().length > 0) return;

        const generating = isGenerating();
        if (generating) {
          sawGenerating = true;
        } else if (sawGenerating) {
          await delay(TURN_SETTLE_MS);
          if (cycle !== completionCycle) return;
          if (busy || inflightBatches.size > 0) return;
          if (collectPendingCards().length > 0) return;
          if (isGenerating()) {
            sawGenerating = true;
            await delay(TURN_COMPLETION_POLL_MS);
            continue;
          }
          postTurnCompleted();
          return;
        } else if (Date.now() - startedAt > TURN_GENERATION_START_TIMEOUT_MS) {
          warn(
            'Turn-completion watcher timed out before generation started; no notification sent.'
          );
          postTurnCompletionTimeout();
          return;
        }
        await delay(TURN_COMPLETION_POLL_MS);
      }
    } finally {
      if (observer) observer.disconnect();
    }
  }

  function armTurnCompletionWatch() {
    completionCycle += 1;
    const cycle = completionCycle;
    watchTurnCompletion(cycle).catch((error) => {
      warn('Turn-completion watcher failed:', error);
    });
  }

  const bridge = Object.freeze({
    version: '1.1.0',
    deliver,
    receiveConfig,
    reapplySetup: runManualSetup,
    requestConfirm,
  });
  // Rust evaluates window.__aistudioAgentBridge.deliver(...) to hand results back.
  window.__aistudioAgentBridge = bridge;

  log('Bridge active on', location.origin);
  requestConfig();
  setInterval(poll, POLL_INTERVAL_MS);
})();
