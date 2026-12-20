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
  }

  querySelectorAll(selector) {
    if (selector === CARD_SELECTOR) {
      return this.cards.filter((card) => card.isConnected);
    }
    if (selector === SUBMIT_BUTTON_SELECTOR) {
      return this.buttons;
    }
    return [];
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
    setTimeout: (callback, milliseconds) => setTimeout(callback, milliseconds),
    clearTimeout,
    Event: FakeEvent,
  });

  vm.runInContext(bridgeSource, context, { filename: 'bridge.js' });

  return {
    document,
    messages,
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
