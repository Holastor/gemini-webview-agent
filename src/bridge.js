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
  });
  // Rust evaluates window.__aistudioAgentBridge.deliver(...) to hand results back.
  window.__aistudioAgentBridge = bridge;

  log('Bridge active on', location.origin);
  requestConfig();
  setInterval(poll, POLL_INTERVAL_MS);
})();
