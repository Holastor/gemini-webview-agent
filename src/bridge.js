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
        return;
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
            return;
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
    submitBatchWithRetries(batch, responsesById)
      .catch((error) => {
        warn(
          'Unexpected failure in the batch submission loop for',
          batchId + ':',
          error && error.message ? error.message : error
        );
      })
      .finally(() => {
        busy = false;
      });
  }

  const bridge = Object.freeze({
    version: '1.0.0',
    deliver,
  });
  // Rust evaluates window.__aistudioAgentBridge.deliver(...) to hand results back.
  window.__aistudioAgentBridge = bridge;

  log('Bridge active on', location.origin);
  setInterval(poll, POLL_INTERVAL_MS);
})();
