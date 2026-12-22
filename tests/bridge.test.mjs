// DOM-level regression tests for src/bridge.js.
//
// Run with: node --test tests/bridge.test.mjs
// The harness intentionally implements only the small DOM surface the bridge
// uses, so no browser or npm dependency is required.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const bridgeSource = fs.readFileSync(new URL('../src/bridge.js', import.meta.url), 'utf8');

const CARD_SELECTOR = 'ms-function-call-chunk';
const TITLE_SELECTOR = '.title-text';
const ARGUMENTS_SELECTOR = 'pre code';
const RESPONSE_INPUT_SELECTOR = 'ms-input-field.function-response-input input';
const SUBMIT_BUTTON_SELECTOR = 'form.input-form button[type="submit"]';
const GENERATING_SELECTORS = new Set([
  'button[aria-label="Stop"]',
  'button[aria-label*="stop generating" i]',
  'button[aria-label*="stop response" i]',
  'button[aria-label*="stop run" i]',
  'ms-run-button button[aria-label*="stop" i]',
  'button.stoppable-spinner',
  '.stoppable-spinner',
]);

const sleep = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));

async function waitFor(predicate, timeoutMilliseconds = 1500) {
  const deadline = Date.now() + timeoutMilliseconds;
  while (!predicate()) {
    if (Date.now() > deadline) throw new Error('condition was not met before the timeout');
    await sleep(20);
  }
}

class FakeEvent {
  constructor(type, options = {}) {
    this.type = type;
    this.bubbles = Boolean(options.bubbles);
  }
}

class FakeInput {
  constructor() {
    this._value = '';
    this.events = [];
  }

  get value() {
    return this._value;
  }

  set value(nextValue) {
    this._value = String(nextValue);
  }

  dispatchEvent(event) {
    this.events.push(event.type);
    return true;
  }
}

class FakeButton {
  constructor({ ariaDisabled = 'false', disabled = false, visible = true } = {}) {
    this.ariaDisabled = ariaDisabled;
    this.disabled = disabled;
    this.hidden = false;
    this.visible = visible;
    this.clicks = 0;
  }

  getAttribute(name) {
    return name === 'aria-disabled' ? this.ariaDisabled : null;
  }

  getClientRects() {
    return this.visible ? [{ width: 40, height: 20 }] : [];
  }

  click() {
    this.clicks += 1;
  }
}

class FakeCard {
  constructor({ name = '', argumentsText = '', hasInput = true } = {}) {
    this.connected = true;
    this.titleElement = { textContent: name };
    this.codeElement = { textContent: argumentsText };
    this.input = hasInput ? new FakeInput() : null;
  }

  get isConnected() {
    return this.connected;
  }

  querySelector(selector) {
    if (selector === TITLE_SELECTOR) return this.titleElement;
    if (selector === ARGUMENTS_SELECTOR) return this.codeElement;
    if (selector === RESPONSE_INPUT_SELECTOR) return this.input;
    return null;
  }

  setArguments(argsOrText) {
    this.codeElement.textContent =
      typeof argsOrText === 'string' ? argsOrText : JSON.stringify(argsOrText);
  }

  setTitle(name) {
    this.titleElement.textContent = name;
  }

  detach() {
    this.connected = false;
  }
}

class FakeDocument {
  constructor() {
    this.cards = [];
    this.buttons = [];
    this.generating = false;
    this.generatingMarker = {
      isConnected: true,
      getClientRects: () => [{ width: 12, height: 12 }],
    };
    const document = this;
    this.runButtonLabel = {
      isConnected: true,
      textContent: 'Run',
      getAttribute: () => null,
      getClientRects: () => [{ width: 40, height: 20 }],
    };
    this.runButton = {
      isConnected: true,
      get textContent() {
        return document.runButtonLabel.textContent + ' Ctrl keyboard_return';
      },
      getAttribute: () => null,
      getClientRects: () => [{ width: 40, height: 20 }],
    };
  }

  querySelectorAll(selector) {
    if (selector === CARD_SELECTOR) {
      return this.cards.filter((card) => card.isConnected);
    }
    if (selector === SUBMIT_BUTTON_SELECTOR) {
      return this.buttons;
    }
    if (GENERATING_SELECTORS.has(selector)) {
      return this.generating ? [this.generatingMarker] : [];
    }
    if (selector === 'ms-run-button .run-button-label' || selector === '.run-button-label') {
      return [this.runButtonLabel];
    }
    if (
      selector === 'ms-run-button button' ||
      selector === 'button.ctrl-enter-submits' ||
      selector === '.composer-send-button button'
    ) {
      return [this.runButton];
    }
    if (selector === 'button') {
      return this.buttons;
    }
    return [];
  }

  setRunButtonLabel(label) {
    this.runButtonLabel.textContent = label;
  }
}

function createHarness(options = {}) {
  const protocol = options.protocol ?? 'https:';
  const hostname = options.hostname ?? 'aistudio.google.com';
  const topLevel = options.topLevel ?? true;
  const document = new FakeDocument();
  const messages = [];
  const logs = [];
  const warnings = [];
  const intervals = [];
  let uuidSequence = 0;

  const locationObject = {
    protocol,
    hostname,
    origin: `${protocol}//${hostname}`,
  };
  const windowObject = {
    HTMLInputElement: FakeInput,
    location: locationObject,
    crypto: {
      randomUUID: () => `00000000-0000-4000-8000-${String(++uuidSequence).padStart(12, '0')}`,
    },
    ipc: {
      postMessage: (text) => {
        messages.push(JSON.parse(text));
      },
    },
    getComputedStyle: () => ({ display: 'inline-block', visibility: 'visible' }),
  };
  windowObject.top = topLevel ? windowObject : {};

  const context = vm.createContext({
    window: windowObject,
    location: locationObject,
    document,
    console: {
      log: (...args) => logs.push(args),
      warn: (...args) => warnings.push(args),
    },
    setInterval: (callback, milliseconds) => {
      intervals.push({ callback, milliseconds });
      return intervals.length;
    },
    setTimeout: (callback, milliseconds) => {
      const handle = setTimeout(callback, milliseconds);
      // Watchers in the bridge may legitimately wait for UI that a fake DOM
      // never renders. Unref harness timers so they cannot keep Node alive.
      if (handle && typeof handle.unref === 'function') handle.unref();
      return handle;
    },
    clearTimeout,
    Event: FakeEvent,
  });

  vm.runInContext(bridgeSource, context, { filename: 'bridge.js' });
  // The bridge requests its setup configuration immediately. Most tests are
  // interested in tool batches, so move that startup request aside.
  const startupMessages = messages.splice(0);

  return {
    document,
    messages,
    startupMessages,
    logs,
    warnings,
    intervals,
    windowObject,
    bridge: windowObject.__aistudioAgentBridge,
    addCard({
      name,
      args = {},
      argsText = JSON.stringify(args),
      titleText = name,
      hasInput = true,
    }) {
      const card = new FakeCard({ name: titleText, argumentsText: argsText, hasInput });
      document.cards.push(card);
      return card;
    },
    addButton(buttonOptions = {}) {
      const button = new FakeButton(buttonOptions);
      document.buttons.push(button);
      return button;
    },
    poll() {
      assert.equal(intervals.length, 1, 'bridge must register exactly one polling interval');
      intervals[0].callback();
    },
    deliver(payload) {
      return windowObject.__aistudioAgentBridge.deliver(payload);
    },
  };
}

function makeResults(messages, index, responseFactory = (request) => ({ ok: true, name: request.name })) {
  return {
    batch_id: messages[index].batch_id,
    results: messages[index].requests.map((request) => ({
      request_id: request.request_id,
      response: responseFactory(request),
    })),
  };
}

test('bridge activates only on the top-level https AI Studio page and polls every 800 ms', () => {
  const allowed = [{ hostname: 'aistudio.google.com' }];
  for (const options of allowed) {
    const harness = createHarness(options);
    assert.equal(typeof harness.bridge?.deliver, 'function', `bridge missing for ${options.hostname}`);
    assert.equal(harness.intervals.length, 1);
    assert.equal(harness.intervals[0].milliseconds, 800);
  }

  const rejected = [
    { hostname: 'google.com' },
    { hostname: 'accounts.google.com' },
    { hostname: 'sites.google.com' },
    { hostname: 'aistudio.google.com.evil.example' },
    { hostname: 'evilaistudio.google.com' },
    { hostname: 'evilgoogle.com' },
    { hostname: 'google.com.evil.example' },
    { hostname: 'example.com' },
    { protocol: 'http:', hostname: 'google.com' },
    { topLevel: false },
  ];
  for (const options of rejected) {
    const harness = createHarness(options);
    assert.equal(harness.bridge, undefined, `bridge unexpectedly active for ${JSON.stringify(options)}`);
    assert.equal(harness.intervals.length, 0);
  }
});

test('a half-streamed card holds back the whole batch until every JSON argument is valid', () => {
  const harness = createHarness();
  const first = harness.addCard({ name: 'list_dir', args: { path: '' } });
  harness.addCard({
    name: 'read_file',
    argsText: '{"file_path": "src/main.rs"', // deliberately incomplete
  });

  harness.poll();
  assert.equal(harness.messages.length, 0, 'incomplete JSON must not be dispatched');

  harness.addCard({ name: 'list_dir', argsText: '', titleText: 'write_file' });
  const incompleteArgs = harness.document.cards.at(-1);
  harness.poll();
  assert.equal(harness.messages.length, 0, 'empty arguments must keep waiting');
  incompleteArgs.detach();

  harness.document.cards[1].setArguments({ file_path: 'src/main.rs' });
  harness.poll();
  assert.equal(harness.messages.length, 1);
  const batch = harness.messages[0];
  assert.equal(batch.type, 'tool_batch');
  assert.match(batch.batch_id, /^batch-/);
  assert.equal(batch.requests.length, 2);
  assert.deepEqual(
    batch.requests.map((request) => request.name),
    ['list_dir', 'read_file']
  );
  assert.deepEqual(batch.requests[0].arguments, { path: '' });
  assert.deepEqual(batch.requests[1].arguments, { file_path: 'src/main.rs' });
  assert.notEqual(batch.requests[0].request_id, batch.requests[1].request_id);
  assert.ok(first);

  // While Rust works, the same cards are claimed and the batch is not re-sent.
  harness.poll();
  assert.equal(harness.messages.length, 1);
});

test('valid but non-object JSON is forwarded so Rust can return a validation error', () => {
  const harness = createHarness();
  harness.addCard({ name: 'read_file', argsText: '["not", "an", "object"]' });

  harness.poll();
  assert.equal(harness.messages.length, 1);
  assert.deepEqual(harness.messages[0].requests[0].arguments, ['not', 'an', 'object']);
});

test('results fill every input with native-setter events, wait 300 ms, and click one active Send', async () => {
  const harness = createHarness();
  const first = harness.addCard({ name: 'read_file', args: { file_path: 'Cargo.toml' } });
  const second = harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const disabledByAria = harness.addButton({ ariaDisabled: 'true' });
  const firstActive = harness.addButton();
  const secondActive = harness.addButton();
  const invisible = harness.addButton({ visible: false });

  harness.poll();
  assert.equal(harness.messages.length, 1);
  const batch = harness.messages[0];
  const payload = makeResults(harness.messages, 0, (request) =>
    request.name === 'read_file'
      ? { ok: true, file_path: 'Cargo.toml', content: 'package' }
      : { ok: true, entries: [] }
  );
  harness.deliver(payload);

  assert.deepEqual(first.input.events, ['input', 'change']);
  assert.deepEqual(second.input.events, ['input', 'change']);
  assert.deepEqual(JSON.parse(first.input.value), payload.results[0].response);
  assert.deepEqual(JSON.parse(second.input.value), payload.results[1].response);
  assert.equal(firstActive.clicks, 0, 'Send must not be clicked immediately');
  assert.equal(secondActive.clicks, 0);
  assert.equal(disabledByAria.clicks, 0);
  assert.equal(invisible.clicks, 0);

  await waitFor(() => firstActive.clicks === 1);
  assert.equal(firstActive.clicks, 1);
  assert.equal(secondActive.clicks, 0, 'only one active Send button may be clicked');
  assert.equal(disabledByAria.clicks, 0);
  assert.equal(invisible.clicks, 0);
  assert.equal(batch.requests.length, 2);

  // Completion unlocks polling for the next model turn.
  await sleep(10);
  harness.addCard({ name: 'search_code', args: { query: 'fn main' } });
  harness.poll();
  assert.equal(harness.messages.length, 2);
  assert.notEqual(harness.messages[1].batch_id, harness.messages[0].batch_id);
  assert.notEqual(
    harness.messages[1].requests[0].request_id,
    harness.messages[0].requests[0].request_id
  );
});

test('a missing result keeps the batch locked and never fills or submits a partial turn', async () => {
  const harness = createHarness();
  const first = harness.addCard({ name: 'list_dir', args: { path: '' } });
  const second = harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const send = harness.addButton();

  harness.poll();
  const batch = harness.messages[0];
  const onlyFirst = {
    batch_id: batch.batch_id,
    results: [
      {
        request_id: batch.requests[0].request_id,
        response: { ok: true, entries: [] },
      },
    ],
  };

  harness.deliver(onlyFirst);
  assert.deepEqual(first.input.events, []);
  assert.deepEqual(second.input.events, []);
  assert.equal(send.clicks, 0);
  assert.ok(
    harness.warnings.some((entry) => entry.map(String).join(' ').includes('is missing'))
  );

  // A second, complete delivery for the same batch still works.
  harness.deliver(makeResults(harness.messages, 0));
  assert.deepEqual(first.input.events, ['input', 'change']);
  assert.deepEqual(second.input.events, ['input', 'change']);
  await waitFor(() => send.clicks === 1);
  assert.equal(send.clicks, 1);
});

test('a recreated Angular card node is found by name and arguments before filling', async () => {
  const harness = createHarness();
  const original = harness.addCard({ name: 'read_file', args: { file_path: 'src/main.rs' } });
  const untouched = harness.addCard({ name: 'list_dir', args: { path: '' } });
  const send = harness.addButton();

  harness.poll();
  const batch = harness.messages[0];

  // Simulate Angular replacing the first card with an equivalent new node.
  original.detach();
  const replacement = harness.addCard({ name: 'read_file', args: { file_path: 'src/main.rs' } });

  assert.equal(harness.deliver(makeResults(harness.messages, 0)), undefined);
  assert.deepEqual(replacement.input.events, ['input', 'change']);
  assert.deepEqual(JSON.parse(replacement.input.value), {
    ok: true,
    name: 'read_file',
  });
  assert.deepEqual(untouched.input.events, ['input', 'change']);
  assert.deepEqual(JSON.parse(untouched.input.value), {
    ok: true,
    name: 'list_dir',
  });
  await waitFor(() => send.clicks === 1);

  // Both the replacement node and the original batch are now claimed/complete.
  const messageCount = harness.messages.length;
  harness.poll();
  assert.equal(harness.messages.length, messageCount);
});

test('two identical calls recreated by Angular are paired in document order', async () => {
  const harness = createHarness();
  const firstOriginal = harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const secondOriginal = harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const send = harness.addButton();

  harness.poll();
  const batch = harness.messages[0];
  assert.equal(batch.requests.length, 2);

  firstOriginal.detach();
  secondOriginal.detach();
  const firstReplacement = harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const secondReplacement = harness.addCard({ name: 'list_dir', args: { path: 'src' } });

  harness.deliver({
    batch_id: batch.batch_id,
    results: [
      { request_id: batch.requests[0].request_id, response: { ok: true, marker: 'first' } },
      { request_id: batch.requests[1].request_id, response: { ok: true, marker: 'second' } },
    ],
  });

  assert.deepEqual(JSON.parse(firstReplacement.input.value), { ok: true, marker: 'first' });
  assert.deepEqual(JSON.parse(secondReplacement.input.value), { ok: true, marker: 'second' });
  await waitFor(() => send.clicks === 1);
  assert.equal(send.clicks, 1);
  assert.equal(harness.messages.length, 1);
});

test('a transiently disabled Send button is retried without re-posting the batch or losing cards', async () => {
  const harness = createHarness();
  const original = harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const send = harness.addButton({ ariaDisabled: 'true' });

  harness.poll();
  assert.equal(harness.messages.length, 1);
  const batch = harness.messages[0];

  // Angular replaces the card and leaves Send disabled for a while. The first
  // full submission round must fail, and the retry must still find this card.
  original.detach();
  const replacement = harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  harness.deliver({
    batch_id: batch.batch_id,
    results: [
      {
        request_id: batch.requests[0].request_id,
        response: { ok: true, marker: 'retried' },
      },
    ],
  });

  assert.deepEqual(JSON.parse(replacement.input.value), { ok: true, marker: 'retried' });
  await sleep(1700);
  assert.equal(send.clicks, 0, 'Send must stay untouched while aria-disabled is true');
  assert.ok(
    harness.warnings.some((entry) => entry.map(String).join(' ').includes('retrying'))
  );

  send.ariaDisabled = 'false';
  await waitFor(() => send.clicks === 1, 5000);
  assert.equal(send.clicks, 1);
  assert.equal(harness.messages.length, 1, 'the batch must not be sent to Rust a second time');
  assert.deepEqual(JSON.parse(replacement.input.value), { ok: true, marker: 'retried' });
});

test('turn_completed is posted after the post-tool generation finishes', async () => {
  const harness = createHarness();
  harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const send = harness.addButton();

  harness.poll();
  assert.equal(harness.messages.length, 1);

  // Generation starts as soon as the function responses are submitted.
  harness.document.generating = true;
  harness.deliver(makeResults(harness.messages, 0));
  await waitFor(() => send.clicks === 1);

  // Let the completion watcher observe the busy state before it goes idle.
  await sleep(500);
  assert.equal(
    harness.messages.some((message) => message.type === 'turn_completed'),
    false,
    'turn_completed must not fire while the model is still generating'
  );

  harness.document.generating = false;
  await waitFor(
    () => harness.messages.some((message) => message.type === 'turn_completed'),
    4000
  );
  const completions = harness.messages.filter((message) => message.type === 'turn_completed');
  assert.equal(completions.length, 1);
  assert.equal(
    harness.messages.filter((message) => message.type === 'tool_batch').length,
    1,
    'turn completion must not re-post the tool batch'
  );
});

test('turn_completed is detected from the Run -> Stop composer button label', async () => {
  const harness = createHarness();
  harness.addCard({ name: 'list_dir', args: { path: 'src' } });
  const send = harness.addButton();

  harness.poll();
  harness.document.setRunButtonLabel('Stop');
  harness.deliver(makeResults(harness.messages, 0));
  await waitFor(() => send.clicks === 1);

  await sleep(500);
  assert.equal(
    harness.messages.some((message) => message.type === 'turn_completed'),
    false,
    'Stop label must be treated as active generation'
  );

  harness.document.setRunButtonLabel('Run');
  await waitFor(
    () => harness.messages.some((message) => message.type === 'turn_completed'),
    4000
  );
  assert.equal(
    harness.messages.filter((message) => message.type === 'turn_completed').length,
    1
  );
});

// ---------------------------------------------------------------------------
// Setup auto-injection harness
// ---------------------------------------------------------------------------

class FakeUiElement {
  constructor(tagName, options = {}) {
    this.tagName = String(tagName).toUpperCase();
    this.attrs = { ...(options.attrs || {}) };
    this.textContent = options.text || '';
    this.children = [];
    this.listeners = {};
    this.events = [];
    this.disabled = Boolean(options.disabled);
    this.hidden = false;
    this.readOnly = false;
    this.visible = options.visible !== false;
    this.isConnected = options.connected !== false;
    this.focusCount = 0;
    this.clicks = 0;
    this.id = options.id || '';
    this.className = options.className || '';
    this.parentElement = null;
    this.title = options.title || '';
    this.type = options.type || '';
    this.style = {};
    this.childQuery = options.childQuery || (() => []);
  }

  getAttribute(name) {
    return Object.prototype.hasOwnProperty.call(this.attrs, name) ? this.attrs[name] : null;
  }

  setAttribute(name, value) {
    this.attrs[name] = String(value);
  }

  removeAttribute(name) {
    delete this.attrs[name];
  }

  getClientRects() {
    return this.visible ? [{ width: 40, height: 20 }] : [];
  }

  focus() {
    this.focusCount += 1;
  }

  dispatchEvent(event) {
    this.events.push(event.type);
    return true;
  }

  addEventListener(type, handler) {
    (this.listeners[type] ||= []).push(handler);
  }

  click() {
    if (this.disabled) return;
    this.clicks += 1;
    const event = {
      preventDefault() {},
      stopPropagation() {},
      stopImmediatePropagation() {},
      target: this,
      currentTarget: this,
    };
    for (const handler of this.listeners.click || []) handler(event);
  }

  appendChild(child) {
    if (!child) return child;
    this.children.push(child);
    child.parentElement = this;
    if (child.isConnected === false) child.isConnected = true;
    return child;
  }

  insertBefore(child, reference) {
    if (!child) return child;
    const index = this.children.indexOf(reference);
    if (index >= 0) this.children.splice(index, 0, child);
    else this.children.push(child);
    child.parentElement = this;
    if (child.isConnected === false) child.isConnected = true;
    return child;
  }

  removeChild(child) {
    const index = this.children.indexOf(child);
    if (index >= 0) this.children.splice(index, 1);
    if (child) child.parentElement = null;
    return child;
  }

  querySelectorAll(selector) {
    return this.childQuery(selector) || [];
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }

  closest() {
    return null;
  }

  matches() {
    return false;
  }

  remove() {
    if (this.parentElement && typeof this.parentElement.removeChild === 'function') {
      this.parentElement.removeChild(this);
    }
    this.isConnected = false;
  }
}

class FakeTextArea extends FakeUiElement {
  constructor(options = {}) {
    super('textarea', options);
    this._value = options.value || '';
  }

  get value() {
    return this._value;
  }

  set value(nextValue) {
    this._value = String(nextValue);
  }
}

function createAutoInjectHarness(options = {}) {
  const messages = [];
  const logs = [];
  const warnings = [];
  const intervals = [];
  let uuidSequence = 0;
  let savedDeclarations = null;
  let systemDialogOpen = false;

  const locationObject = {
    protocol: 'https:',
    hostname: 'aistudio.google.com',
    origin: 'https://aistudio.google.com',
    pathname: options.pathname || '/app/prompts/new_chat',
  };

  const prompt = new FakeTextArea({
    value: options.promptValue || '',
    attrs: { 'aria-label': 'Enter a prompt' },
  });
  const systemTextarea = new FakeTextArea({
    attrs: {
      'aria-label': 'System instructions',
      placeholder: 'Optional tone and style instructions',
    },
  });
  const systemCloseButton = new FakeUiElement('button', {
    attrs: { 'aria-label': 'Close panel' },
    text: 'close',
  });
  const systemDialog = new FakeUiElement('mat-dialog-container', {
    visible: false,
    connected: false,
    childQuery: (selector) => {
      if (selector === 'button' || /close|cancel/i.test(selector)) return [systemCloseButton];
      if (selector === 'textarea') return [systemTextarea];
      return [];
    },
  });
  const systemCard = new FakeUiElement('button', {
    attrs: { 'aria-label': 'System instructions' },
    text: 'System instructionsOptional tone and style instructions for the model',
  });
  if (options.systemInDialog) {
    systemTextarea.visible = false;
    systemCard.addEventListener('click', () => {
      systemDialogOpen = true;
      systemDialog.visible = true;
      systemDialog.isConnected = true;
      systemTextarea.visible = true;
    });
    systemCloseButton.addEventListener('click', () => {
      systemDialogOpen = false;
      systemDialog.visible = false;
      systemDialog.isConnected = false;
      systemTextarea.visible = false;
    });
    systemTextarea.closest = (selector) => (/dialog/i.test(selector) ? systemDialog : null);
  }
  const functionToggle = new FakeUiElement('button', {
    attrs: { role: 'switch', 'aria-checked': 'false' },
  });
  const editButton = new FakeUiElement('button', {
    attrs: { 'aria-label': 'Edit function declarations' },
    disabled: true,
  });
  const functionContainer = new FakeUiElement('div', {
    attrs: { 'data-test-id': 'functionCallingTooltip' },
    childQuery: (selector) => {
      if (selector === 'button[role="switch"]') return [functionToggle];
      if (selector === 'button.edit-function-declarations-button') return [editButton];
      return [];
    },
  });
  const dialogTextarea = new FakeTextArea({});
  const visualTab = new FakeUiElement('button', {
    attrs: { role: 'tab', 'aria-selected': 'true' },
    text: 'Visual Editor',
  });
  const codeTab = new FakeUiElement('button', {
    attrs: { role: 'tab', 'aria-selected': 'false' },
    text: 'Code Editor',
  });
  const saveButton = new FakeUiElement('button', {
    attrs: { 'aria-label': 'Save the current function declarations' },
    text: 'Save',
  });
  const cancelButton = new FakeUiElement('button', {
    attrs: { 'aria-label': 'Cancel' },
    text: 'Cancel',
  });
  const dialog = new FakeUiElement('ms-edit-function-declarations-dialog', {
    text: 'Function declarations',
    visible: false,
    connected: false,
    childQuery: (selector) => {
      if (selector === 'button[role="tab"]') return [visualTab, codeTab];
      if (
        selector === 'textarea' ||
        selector === 'ms-text-editor textarea' ||
        selector === 'textarea[placeholder*="Tab"]'
      ) {
        return [dialogTextarea];
      }
      if (
        selector.startsWith('button[aria-label="Save') ||
        selector.startsWith('button[aria-label*="save')
      ) {
        return [saveButton];
      }
      if (
        selector === 'button[aria-label="Cancel"]' ||
        selector === 'button[aria-label="Close"]' ||
        selector === 'button[aria-label*="cancel" i]' ||
        selector === 'button[aria-label*="close" i]' ||
        selector === 'button.close-button'
      ) {
        return [cancelButton];
      }
      if (selector === 'button') return [visualTab, codeTab, saveButton, cancelButton];
      return [];
    },
  });

  function openDialog() {
    dialog.visible = true;
    dialog.isConnected = true;
    visualTab.setAttribute('aria-selected', 'true');
    codeTab.setAttribute('aria-selected', 'false');
  }

  function closeDialog() {
    dialog.visible = false;
    dialog.isConnected = false;
  }

  editButton.addEventListener('click', openDialog);
  functionToggle.addEventListener('click', () => {
    functionToggle.setAttribute('aria-checked', 'true');
    editButton.disabled = false;
  });
  visualTab.addEventListener('click', () => {
    visualTab.setAttribute('aria-selected', 'true');
    codeTab.setAttribute('aria-selected', 'false');
  });
  codeTab.addEventListener('click', () => {
    codeTab.setAttribute('aria-selected', 'true');
    visualTab.setAttribute('aria-selected', 'false');
  });
  saveButton.addEventListener('click', () => {
    savedDeclarations = dialogTextarea.value;
    closeDialog();
  });
  cancelButton.addEventListener('click', closeDialog);

  const document = new FakeUiElement('document', {
    childQuery: (selector) => {
      if (selector === 'textarea[aria-label="Enter a prompt"]') return [prompt];
      if (selector === 'textarea[aria-label*="system instruction" i]') {
        if (!options.systemInDialog) return [systemTextarea];
        return systemDialogOpen ? [systemTextarea] : [];
      }
      if (selector === 'button.system-instructions-card') {
        return options.systemInDialog ? [systemCard] : [];
      }
      if (selector === '[data-test-id="functionCallingTooltip"]') return [functionContainer];
      if (selector === 'ms-edit-function-declarations-dialog') {
        return dialog.isConnected ? [dialog] : [];
      }
      if (selector === 'ms-chat-turn, .chat-turn-container') return options.chatTurns || [];
      if (GENERATING_SELECTORS.has(selector)) return [];
      return [];
    },
  });
  document.title = options.title || 'Untitled prompt - Google AI Studio';
  document.readyState = 'complete';
  document.head = new FakeUiElement('head');
  document.body = new FakeUiElement('body');
  document.getElementById = (id) => {
    for (const element of [...document.head.children, ...document.body.children]) {
      if (element.id === id) return element;
    }
    return null;
  };
  document.createElement = (tagName) => new FakeUiElement(tagName);

  const windowObject = {
    HTMLInputElement: FakeInput,
    HTMLTextAreaElement: FakeTextArea,
    document,
    location: locationObject,
    crypto: {
      randomUUID: () => `00000000-0000-4000-8000-${String(++uuidSequence).padStart(12, '0')}`,
    },
    ipc: {
      postMessage: (text) => {
        messages.push(JSON.parse(text));
      },
    },
    getComputedStyle: () => ({ display: 'inline-block', visibility: 'visible' }),
  };
  windowObject.top = windowObject;

  const context = vm.createContext({
    window: windowObject,
    location: locationObject,
    document,
    console: {
      log: (...args) => logs.push(args),
      warn: (...args) => warnings.push(args),
    },
    setInterval: (callback, milliseconds) => {
      intervals.push({ callback, milliseconds });
      return intervals.length;
    },
    setTimeout: (callback, milliseconds) => {
      const handle = setTimeout(callback, milliseconds);
      if (handle && typeof handle.unref === 'function') handle.unref();
      return handle;
    },
    clearTimeout,
    Event: FakeEvent,
  });

  vm.runInContext(bridgeSource, context, { filename: 'bridge.js' });
  const startupMessages = messages.splice(0);

  return {
    windowObject,
    document,
    bridge: windowObject.__aistudioAgentBridge,
    messages,
    startupMessages,
    logs,
    warnings,
    intervals,
    prompt,
    systemTextarea,
    systemCard,
    systemDialog,
    systemCloseButton,
    functionToggle,
    editButton,
    functionContainer,
    dialog,
    dialogTextarea,
    visualTab,
    codeTab,
    saveButton,
    cancelButton,
    getSavedDeclarations: () => savedDeclarations,
  };
}

function sampleBridgeConfig(overrides = {}) {
  return {
    auto_inject_setup: true,
    system_instructions: 'You are a careful local coding agent for this test.',
    function_declarations_json: JSON.stringify(
      [
        {
          name: 'list_dir',
          description: 'List a directory.',
          parameters: {
            type: 'object',
            properties: { path: { type: 'string' } },
            required: ['path'],
          },
        },
      ],
      null,
      2
    ),
    ...overrides,
  };
}

test('bridge requests setup config on load and auto-injects it into a new empty chat', async () => {
  const harness = createAutoInjectHarness();
  assert.deepEqual(harness.startupMessages, [{ type: 'get_config' }]);

  const config = sampleBridgeConfig();
  harness.bridge.receiveConfig(config);

  await waitFor(
    () => harness.getSavedDeclarations() === config.function_declarations_json,
    5000
  );
  assert.equal(harness.systemTextarea.value, config.system_instructions);
  assert.ok(harness.systemTextarea.focusCount > 0, 'focus must be emulated');
  assert.deepEqual(harness.systemTextarea.events, ['input', 'change']);

  assert.ok(harness.functionToggle.clicks >= 1, 'Function calling toggle must be enabled');
  assert.equal(harness.functionToggle.getAttribute('aria-checked'), 'true');
  assert.equal(harness.editButton.disabled, false);
  assert.equal(harness.codeTab.getAttribute('aria-selected'), 'true');
  assert.deepEqual(harness.dialogTextarea.events, ['input', 'change']);
  assert.equal(harness.dialogTextarea.value, config.function_declarations_json);
  assert.equal(harness.dialog.isConnected, false, 'Save must close the dialog');

  const fab = harness.document.getElementById('aistudio-agent-reapply-setup');
  assert.ok(fab, 'floating re-apply button must be added');
  assert.match(fab.title, /Ctrl\+Shift\+I/);

  const injected = harness.messages.filter(
    (message) => message.type === 'tool_batch' || message.type === 'turn_completed'
  );
  assert.deepEqual(injected, [], 'auto-injection must not trigger tool batches or notifications');
});

test('auto-injection respects auto_inject_setup=false and the floating button reapplies it manually', async () => {
  const harness = createAutoInjectHarness();
  const config = sampleBridgeConfig({ auto_inject_setup: false });
  harness.bridge.receiveConfig(config);

  await sleep(900);
  assert.equal(harness.systemTextarea.value, '');
  assert.equal(harness.getSavedDeclarations(), null);
  assert.equal(harness.editButton.clicks, 0);

  const fab = harness.document.getElementById('aistudio-agent-reapply-setup');
  assert.ok(fab);
  fab.click();

  await waitFor(
    () => harness.getSavedDeclarations() === config.function_declarations_json,
    5000
  );
  assert.equal(harness.systemTextarea.value, config.system_instructions);
  assert.equal(harness.functionToggle.getAttribute('aria-checked'), 'true');
});

test('auto-injection stays inactive outside a new empty chat', async () => {
  const harness = createAutoInjectHarness({
    pathname: '/app/prompts/existing-chat',
    title: 'Existing prompt - Google AI Studio',
    promptValue: '',
    chatTurns: [{}],
  });
  const config = sampleBridgeConfig();
  harness.bridge.receiveConfig(config);

  await sleep(900);
  assert.equal(harness.systemTextarea.value, '');
  assert.equal(harness.getSavedDeclarations(), null);
  assert.equal(harness.editButton.clicks, 0);
  assert.ok(harness.document.getElementById('aistudio-agent-reapply-setup'));
});

test('auto-injection opens and closes the card-based System instructions editor', async () => {
  const harness = createAutoInjectHarness({ systemInDialog: true });
  const config = sampleBridgeConfig();
  harness.bridge.receiveConfig(config);

  await waitFor(
    () => harness.getSavedDeclarations() === config.function_declarations_json,
    5000
  );
  assert.equal(harness.systemTextarea.value, config.system_instructions);
  assert.ok(harness.systemCard.clicks >= 1, 'the System instructions card must be opened');
  assert.ok(harness.systemCloseButton.clicks >= 1, 'the editor dialog must be closed');
  assert.equal(harness.systemDialog.isConnected, false);
  assert.ok(harness.systemTextarea.events.includes('input'));
  assert.ok(harness.systemTextarea.events.includes('change'));
});

// ---------------------------------------------------------------------------
// In-app confirmation harness
// ---------------------------------------------------------------------------

function createConfirmationHarness(options = {}) {
  const messages = [];
  const logs = [];
  const warnings = [];
  const intervals = [];
  const copiedTexts = [];
  let uuidSequence = 0;

  const body = new FakeUiElement('body');
  const head = new FakeUiElement('head');
  const composerParent = new FakeUiElement('div');
  const composer = new FakeUiElement('ms-prompt-box');
  const prompt = new FakeTextArea({
    attrs: { 'aria-label': 'Enter a prompt' },
  });
  composer.appendChild(prompt);
  composerParent.appendChild(composer);
  body.appendChild(composerParent);

  const document = new FakeUiElement('document', {
    childQuery: (selector) => {
      if (selector === 'textarea[aria-label="Enter a prompt"]') return [prompt];
      if (selector === 'ms-prompt-box') {
        return options.withComposer === false ? [] : [composer];
      }
      if (selector === 'ms-chat-turn, .chat-turn-container') return [];
      if (GENERATING_SELECTORS.has(selector)) return [];
      return [];
    },
  });
  document.title = 'Google AI Studio';
  document.readyState = 'complete';
  document.head = head;
  document.body = body;
  document.activeElement = null;

  function findElementById(root, id) {
    if (!root || root.isConnected === false) return null;
    if (root.id === id) return root;
    for (const child of root.children || []) {
      const found = findElementById(child, id);
      if (found) return found;
    }
    return null;
  }

  document.getElementById = (id) =>
    findElementById(head, id) || findElementById(body, id);
  document.createElement = (tagName) =>
    tagName === 'textarea' ? new FakeTextArea({}) : new FakeUiElement(tagName);

  const locationObject = {
    protocol: 'https:',
    hostname: 'aistudio.google.com',
    origin: 'https://aistudio.google.com',
    pathname: '/prompts/new_chat',
  };
  const windowObject = {
    HTMLInputElement: FakeInput,
    HTMLTextAreaElement: FakeTextArea,
    document,
    location: locationObject,
    navigator: {
      clipboard: {
        writeText: async (text) => {
          copiedTexts.push(String(text));
        },
      },
    },
    crypto: {
      randomUUID: () =>
        `00000000-0000-4000-8000-${String(++uuidSequence).padStart(12, '0')}`,
    },
    ipc: {
      postMessage: (text) => {
        messages.push(JSON.parse(text));
      },
    },
    getComputedStyle: () => ({ display: 'inline-block', visibility: 'visible' }),
  };
  windowObject.top = windowObject;

  const context = vm.createContext({
    window: windowObject,
    location: locationObject,
    document,
    console: {
      log: (...args) => logs.push(args),
      warn: (...args) => warnings.push(args),
    },
    setInterval: (callback, milliseconds) => {
      intervals.push({ callback, milliseconds });
      return intervals.length;
    },
    setTimeout: (callback, milliseconds) => {
      const handle = setTimeout(callback, milliseconds);
      if (handle && typeof handle.unref === 'function') handle.unref();
      return handle;
    },
    clearTimeout,
    Event: FakeEvent,
  });

  vm.runInContext(bridgeSource, context, { filename: 'bridge.js' });
  const startupMessages = messages.splice(0);

  function dispatchKey(key, extra = {}) {
    const event = {
      type: 'keydown',
      key,
      ctrlKey: false,
      metaKey: false,
      altKey: false,
      shiftKey: false,
      isComposing: false,
      repeat: false,
      target: document.activeElement || body,
      defaultPrevented: false,
      propagationStopped: false,
      immediatePropagationStopped: false,
      preventDefault() {
        this.defaultPrevented = true;
      },
      stopPropagation() {
        this.propagationStopped = true;
      },
      stopImmediatePropagation() {
        this.immediatePropagationStopped = true;
      },
      ...extra,
    };
    for (const handler of [...(document.listeners.keydown || [])]) {
      handler(event);
      if (event.immediatePropagationStopped) break;
    }
    return event;
  }

  return {
    windowObject,
    document,
    bridge: windowObject.__aistudioAgentBridge,
    messages,
    startupMessages,
    logs,
    warnings,
    intervals,
    prompt,
    composer,
    composerParent,
    copiedTexts,
    dispatchKey,
    configure(overrides = {}) {
      windowObject.__aistudioAgentBridge.receiveConfig({
        auto_inject_setup: false,
        system_instructions: '',
        function_declarations_json: '',
        ...overrides,
      });
    },
  };
}

function confirmationRequest(id, toolName, overrides = {}) {
  return {
    id,
    tool_name: toolName,
    action_badge: toolName === 'edit_file' ? 'EDIT' : 'WRITE',
    summary: toolName === 'edit_file' ? 'src/app.js' : 'src/new.js',
    details: 'Confirmation requested by the local agent.',
    diff_preview: null,
    ...overrides,
  };
}

test('confirmation card renders the diff above the prompt composer', async () => {
  const harness = createConfirmationHarness();
  harness.configure();
  harness.bridge.requestConfirm(
    confirmationRequest(1, 'edit_file', {
      summary: 'src/app.js',
      diff_preview:
        '@@ -1,3 +1,3 @@\n context\n-old line\n+new line\n... truncated ...\n',
    })
  );

  const host = harness.document.getElementById('aistudio-agent-confirm-host');
  assert.ok(host, 'confirmation host must be mounted');
  assert.equal(host.parentElement, harness.composerParent);
  assert.equal(
    harness.composerParent.children.indexOf(host) + 1,
    harness.composerParent.children.indexOf(harness.composer),
    'card host must sit directly above the prompt composer'
  );
  assert.equal(
    harness.document.getElementById('aistudio-agent-confirm-badge').textContent,
    'EDIT'
  );
  assert.equal(
    harness.document.getElementById('aistudio-agent-confirm-tool').textContent,
    'edit_file'
  );
  assert.equal(
    harness.document.getElementById('aistudio-agent-confirm-summary').textContent,
    'src/app.js'
  );
  assert.equal(
    harness.document.getElementById('aistudio-agent-confirm-note').textContent,
    'Write/shell actions modify your local workspace.'
  );

  const diff = harness.document.getElementById('aistudio-agent-confirm-diff');
  assert.ok(diff, 'diff preview must be rendered');
  assert.equal(diff.children.length, 5);
  assert.match(diff.children[0].className, /diff-hunk/);
  assert.equal(diff.children[1].className, 'aistudio-agent-confirm-diff-line');
  assert.match(diff.children[2].className, /diff-del/);
  assert.match(diff.children[3].className, /diff-add/);
  assert.match(diff.children[4].className, /diff-meta/);
  assert.equal(diff.children[2].textContent, '-old line');
  assert.equal(diff.children[3].textContent, '+new line');

  const style = harness.document.getElementById('aistudio-agent-confirm-style').textContent;
  for (const needle of [
    '#1e1f20',
    '#333537',
    'border-radius: 12px',
    'max-height: 220px',
    'overflow-y: auto',
    'rgba(244, 67, 54, 0.16)',
    '#f28b82',
    'rgba(76, 175, 80, 0.16)',
    '#81c995',
    '#8ab4f8',
  ]) {
    assert.ok(style.includes(needle), `confirmation style must include ${needle}`);
  }

  harness.document.getElementById('aistudio-agent-confirm-copy').click();
  await waitFor(() => harness.copiedTexts.length === 1);
  assert.equal(harness.copiedTexts[0], 'src/app.js');
});

test('confirmation queue handles Confirm, Deny, Remember, and reset', () => {
  const harness = createConfirmationHarness();
  harness.configure();
  harness.bridge.requestConfirm(confirmationRequest(1, 'edit_file'));
  harness.bridge.requestConfirm(confirmationRequest(2, 'edit_file'));
  harness.bridge.requestConfirm(confirmationRequest(3, 'write_file'));

  assert.equal(
    harness.document.getElementById('aistudio-agent-confirm-tool').textContent,
    'edit_file'
  );
  const remember = harness.document.getElementById('aistudio-agent-confirm-remember');
  remember.checked = true;
  harness.document.getElementById('aistudio-agent-confirm-accept').click();

  let results = harness.messages.filter((message) => message.type === 'confirm_result');
  assert.deepEqual(
    results.map(({ id, allow, remember: remembered }) => ({ id, allow, remembered })),
    [
      { id: 1, allow: true, remembered: true },
      { id: 2, allow: true, remembered: true },
    ],
    'remembering edit_file must auto-approve queued edit_file calls only'
  );
  assert.equal(
    harness.document.getElementById('aistudio-agent-confirm-tool').textContent,
    'write_file'
  );

  const resetButton = harness.document.getElementById('aistudio-agent-reset-remembered');
  assert.equal(resetButton.style.display, 'inline-flex');
  assert.equal(resetButton.textContent, 'Reset remembered (1)');

  harness.bridge.requestConfirm(confirmationRequest(4, 'edit_file'));
  results = harness.messages.filter((message) => message.type === 'confirm_result');
  assert.deepEqual(
    results.map(({ id, allow, remember: remembered }) => ({ id, allow, remembered })),
    [
      { id: 1, allow: true, remembered: true },
      { id: 2, allow: true, remembered: true },
      { id: 4, allow: true, remembered: true },
    ],
    'future edit_file calls must be auto-approved while remembered'
  );
  assert.equal(
    harness.document.getElementById('aistudio-agent-confirm-tool').textContent,
    'write_file'
  );

  harness.document.getElementById('aistudio-agent-confirm-deny').click();
  results = harness.messages.filter((message) => message.type === 'confirm_result');
  assert.deepEqual(results.at(-1), {
    type: 'confirm_result',
    id: 3,
    allow: false,
    remember: false,
  });
  assert.equal(harness.document.getElementById('aistudio-agent-confirm-card'), null);

  resetButton.click();
  assert.ok(
    harness.messages.some((message) => message.type === 'clear_remembered_confirmations')
  );
  assert.equal(resetButton.style.display, 'none');

  harness.bridge.requestConfirm(confirmationRequest(5, 'edit_file'));
  assert.ok(harness.document.getElementById('aistudio-agent-confirm-card'));
  harness.document.getElementById('aistudio-agent-confirm-accept').click();
  results = harness.messages.filter((message) => message.type === 'confirm_result');
  assert.deepEqual(results.at(-1), {
    type: 'confirm_result',
    id: 5,
    allow: true,
    remember: false,
  });
  assert.equal(harness.document.getElementById('aistudio-agent-confirm-card'), null);
});

test('confirmation keyboard shortcuts respect prompt focus and Escape', () => {
  const harness = createConfirmationHarness();
  harness.configure();
  harness.bridge.requestConfirm(confirmationRequest(10, 'edit_file'));

  harness.document.activeElement = harness.prompt;
  harness.dispatchKey('Enter');
  assert.equal(
    harness.messages.some((message) => message.type === 'confirm_result'),
    false,
    'Enter in the chat prompt must not confirm a destructive action'
  );
  assert.ok(harness.document.getElementById('aistudio-agent-confirm-card'));

  harness.document.activeElement = harness.document.body;
  harness.dispatchKey('Enter');
  let results = harness.messages.filter((message) => message.type === 'confirm_result');
  assert.deepEqual(results, [
    { type: 'confirm_result', id: 10, allow: true, remember: false },
  ]);
  assert.equal(harness.document.getElementById('aistudio-agent-confirm-card'), null);

  harness.bridge.requestConfirm(confirmationRequest(11, 'write_file'));
  harness.document.activeElement = harness.prompt;
  harness.dispatchKey('Escape');
  results = harness.messages.filter((message) => message.type === 'confirm_result');
  assert.deepEqual(results.at(-1), {
    type: 'confirm_result',
    id: 11,
    allow: false,
    remember: false,
  });
  assert.equal(harness.document.getElementById('aistudio-agent-confirm-card'), null);
});

test('remembered confirmations are restored from Rust config and can be cleared', () => {
  const harness = createConfirmationHarness();
  harness.configure({ remembered_confirmations: ['edit_file'] });

  const resetButton = harness.document.getElementById('aistudio-agent-reset-remembered');
  assert.equal(resetButton.style.display, 'inline-flex');
  assert.equal(resetButton.textContent, 'Reset remembered (1)');

  harness.bridge.requestConfirm(confirmationRequest(20, 'edit_file'));
  assert.equal(harness.document.getElementById('aistudio-agent-confirm-card'), null);
  assert.deepEqual(
    harness.messages.filter((message) => message.type === 'confirm_result'),
    [{ type: 'confirm_result', id: 20, allow: true, remember: true }]
  );

  resetButton.click();
  assert.ok(
    harness.messages.some((message) => message.type === 'clear_remembered_confirmations')
  );
  harness.bridge.requestConfirm(confirmationRequest(21, 'edit_file'));
  assert.ok(harness.document.getElementById('aistudio-agent-confirm-card'));
});

test('confirmation card falls back to a floating block without a prompt composer', () => {
  const harness = createConfirmationHarness({ withComposer: false });
  harness.configure();
  harness.bridge.requestConfirm(confirmationRequest(30, 'write_file'));

  const host = harness.document.getElementById('aistudio-agent-confirm-host');
  assert.ok(host);
  assert.equal(host.parentElement, harness.document.body);
  assert.match(host.className, /aistudio-agent-confirm-host-floating/);
  assert.equal(host.style.position, 'fixed');
  assert.ok(harness.document.getElementById('aistudio-agent-confirm-card'));
});
