import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

const dashboard = readFileSync(new URL('../src-tauri/src/portable_qa/dashboard.js', import.meta.url), 'utf8');

class Element {
  constructor(tagName) {
    this.tagName = tagName;
    this.children = [];
    this.listeners = new Map();
    this.attributes = new Map();
    this.text = '';
    this.dataset = {};
    this.classList = new Set();
  }
  addEventListener(type, listener) { this.listeners.set(type, listener); }
  dispatch(type) { return this.listeners.get(type)?.(); }
  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.children = children; }
  setAttribute(name, value) { this.attributes.set(name, value); }
  contains(element) { return this === element || this.children.some(child => child.contains(element)); }
  closest() { return null; }
  focus() {}
  querySelector(selector) {
    const id = /^\[data-testid=(.+)\]$/.exec(selector)?.[1];
    return this.children.find(child => id && child.dataset.testid === id || selector === `.${child.className}`)
      ?? this.children.map(child => child.querySelector(selector)).find(Boolean);
  }
  get textContent() { return this.text + this.children.map(node => node.textContent).join(''); }
  set textContent(value) { this.text = value; this.children = []; }
  set innerHTML(_) { assert.fail('The dashboard must not parse synthetic content as HTML'); }
  insertAdjacentHTML() { assert.fail('The dashboard must not parse synthetic content as HTML'); }
}

function dashboardHarness() {
  const elements = new Map([
    ['session-marker', new Element('code')],
    ['samples', new Element('ul')],
    ['status', new Element('p')],
    ['refresh', new Element('button')],
    ['open-settings', new Element('button')],
  ]);
  const requests = [];
  const window = new Element('window');
  window.__TAURI__ = { core: { invoke(command, args) {
    assert.equal(args, undefined, 'QA commands take no frontend arguments');
    assert.ok(['qa_snapshot', 'open_mcp_settings'].includes(command), command);
    return new Promise((resolve, reject) => requests.push({ command, resolve, reject }));
  } } };
  const titleChanges = [];
  const document = {
    set title(value) { titleChanges.push([value, elements.get('samples').textContent]); },
    getElementById: id => elements.get(id),
    createElement(tag) {
      assert.ok(['li', 'div', 'span', 'h3', 'p'].includes(tag), `Unexpected element: ${tag}`);
      return new Element(tag);
    },
  };
  runInNewContext(dashboard, { document, window });
  return { elements, requests, window, titleChanges };
}

const marker = '123456789abc4def8123456789abcdef';
const fixture = (text, truncated = false) => JSON.stringify({
  marker,
  samples: [{ kind: 'note', title: 'Учебная 🧪', text, truncated }],
});
const flushed = () => new Promise(resolve => setImmediate(resolve));

test('signals native readiness only after rendering the newest valid snapshot', async () => {
  const { requests, window, elements, titleChanges } = dashboardHarness();
  assert.deepEqual(titleChanges, []);
  window.dispatch('focus');
  requests[0].resolve(fixture('stale valid record'));
  await flushed();
  assert.deepEqual(titleChanges, []);
  requests[1].resolve(fixture('🧪'.repeat(301)));
  await flushed();
  assert.deepEqual(titleChanges, []);
  elements.get('refresh').dispatch('click');
  requests[2].reject(new Error('native read failed'));
  await flushed();
  assert.deepEqual(titleChanges, []);
  elements.get('refresh').dispatch('click');
  const text = 'sample text 🧪';
  requests[3].resolve(fixture(text));
  await flushed();
  assert.deepEqual(titleChanges, [['Keyboard Helper QA', `ЗаметкаУчебная 🧪${text}`]]);
});

test('refreshes on first load, focus, and button; renders only the newest response as text', async () => {
  const { elements, requests, window } = dashboardHarness();
  assert.equal(requests[0]?.command, 'qa_snapshot', 'initial load should read the snapshot');
  requests[0].resolve(fixture('исходный текст'));
  await flushed();
  assert.match(elements.get('session-marker').textContent, /^12345678/);
  assert.match(elements.get('samples').textContent, /Учебная 🧪.*исходный текст/s);

  window.dispatch('focus');
  elements.get('refresh').dispatch('click');
  assert.deepEqual(requests.map(call => call.command), Array(3).fill('qa_snapshot'));
  const edited = '<img src=x onerror="window.pwned=1"> & 🧪';
  requests[2].resolve(fixture(edited, true));
  await flushed();
  requests[1].resolve(fixture('устаревший текст'));
  await flushed();
  assert.ok(elements.get('samples').textContent.includes(edited));
  assert.doesNotMatch(elements.get('samples').textContent, /устаревший текст/);
  assert.equal(window.pwned, undefined);
  assert.match(elements.get('samples').textContent, /сокращён/i);

  elements.get('open-settings').dispatch('click');
  assert.equal(requests[3]?.command, 'open_mcp_settings');
  requests[3].resolve();
  await flushed();
});

test('rejects malformed or oversized snapshots and hides native error details', async () => {
  const { elements, requests } = dashboardHarness();
  assert.equal(requests[0]?.command, 'qa_snapshot');
  requests[0].resolve(fixture('🧪'.repeat(301)));
  await flushed();
  assert.match(elements.get('status').textContent, /Не удалось/);
  assert.equal(elements.get('samples').textContent, '');

  elements.get('refresh').dispatch('click');
  requests[1].reject(new Error('opaque-detail-must-not-leak'));
  await flushed();
  assert.match(elements.get('status').textContent, /Не удалось/);
  assert.doesNotMatch(elements.get('status').textContent, /opaque-detail/);
});

const importUrl = source => `data:text/javascript;base64,${Buffer.from(source).toString('base64')}`;
const viewUrl = new URL('../src/mcp-settings/view.js', import.meta.url);
const historyImport = importUrl(readFileSync(new URL('./history.js', viewUrl), 'utf8'));
// Import the real module without mounting its native document.
globalThis.document = { getElementById: () => null };
const view = await import(importUrl(readFileSync(viewUrl, 'utf8').replace('./history.js', historyImport)));
delete globalThis.document;
const endpoint = String.raw`\\.\pipe\keyboard-helper-mcp-36f18bb1-2a79-4000-b1f3-a9d7e6865859`;
const helper = String.raw`C:\QA Test\keyboard-helper-mcp.exe`;
const status = { enabled: true, has_credential: true, endpoint };
const setup = header => `${header}\ncommand = ${JSON.stringify(helper)}\n` +
  `args = ["--endpoint", ${JSON.stringify(endpoint)}]\nenv_vars = ["KEYBOARD_HELPER_MCP_TOKEN"]\n`;
const qaHeader = '[mcp_servers.keyboard_helper_qa]';
const prodHeader = '[mcp_servers.keyboard_helper]';

const operation = {
  operation_id: 'sample', sequence: 1, source: 'agent', created_at: '2026-01-01 12:00:00',
  sync_status: 'pending', unit_count: 1, undone_count: 0, label: 'Учебная правка',
};

function settingsHarness() {
  const root = new Element('main');
  root.id = 'mcp-settings';
  const window = new Element('window');
  window.removeEventListener = type => window.listeners.delete(type);
  globalThis.window = window;
  globalThis.document = {
    documentElement: {}, createElement: tag => new Element(tag),
    createTextNode: text => Object.assign(new Element('#text'), { textContent: text }),
  };
  const requests = [];
  const dispose = view.renderAgentSettings(root, (command, args) => new Promise((resolve, reject) => {
    requests.push({ command, args, resolve, reject });
  }));
  return {
    root, requests, window,
    control: id => root.querySelector(`[data-testid=mcp-${id}]`),
    dispose() {
      dispose();
      delete globalThis.window;
      delete globalThis.document;
    },
  };
}

function settingsWire(portableQa) {
  return JSON.stringify({
    status: { ...status, modules: ['tasks'], note_folder_uuids: [], endpoint_error: null,
      trusted_writes_enabled: false, write_review: null },
    folders: [], folders_truncated: false, language: 'en', platform: 'windows',
    setup: setup(portableQa ? qaHeader : prodHeader), ...(portableQa ? { portable_qa: true } : {}),
  });
}

test('journal is unavailable until the first successful settings read', async t => {
  const h = settingsHarness();
  t.after(h.dispose);
  assert.equal(h.control('history').disabled, true, 'not actionable while loading');
  h.requests[0].reject(new Error('initial settings read failed'));
  await flushed();
  assert.equal(h.control('history').disabled, true, 'not actionable with unknown identity');
  h.control('history').dispatch('click');
  assert.deepEqual(h.requests.map(r => r.command), ['agent_get_settings']);
  h.control('refresh').dispatch('click');
  h.requests[1].resolve(settingsWire(false));
  await flushed();
  assert.equal(h.control('history').disabled, false, 'ordinary journal remains available');
});

test('MCP keeps trusted QA identity and local-only journal after a settings read error', async t => {
  for (const action of ['refresh', 'focus', 'copy-setup']) {
    await t.test(action, async t => {
      const h = settingsHarness();
      t.after(h.dispose);
      h.requests[0].resolve(settingsWire(true));
      await flushed();
      assert.match(h.root.textContent, /Local MCP · QA/);
      if (action === 'focus') h.window.dispatch('focus');
      else h.control(action).dispatch('click');
      assert.equal(h.requests[1]?.command, 'agent_get_settings');
      h.requests[1].reject(new Error('settings read failed'));
      await flushed();
      assert.match(h.control('error').textContent, /Could not complete the request/);
      assert.match(h.root.textContent, /Local MCP · QA.*sample data/s);
      assert.equal(h.control('history').disabled, false);
      h.control('history').dispatch('click');
      assert.equal(h.requests[2]?.command, 'agent_list_operations');
      assert.deepEqual(h.requests[2].args, { before: null, limit: 20 });
      h.requests[2].resolve(JSON.stringify({ entries: [operation], unread_count: 1, storage_bytes: 123, next_before: null }));
      await flushed();
      assert.match(h.root.textContent, /Only in this QA session/);
      assert.doesNotMatch(h.root.textContent, /Sync pending/);
    });
  }
});

test('QA setup shows a separate server for native and WSL, with safe RU and EN instructions', () => {
  assert.equal(typeof view.setupPresentation, 'function', 'QA setup localization is missing');
  for (const language of ['ru', 'en']) {
    for (const client of ['native', 'wsl']) {
      const current = { status, setup: setup(qaHeader), platform: 'windows', portable_qa: true };
      const qa = view.setupPresentation(current, language, client);
      assert.equal(qa.config.split('\n')[0], qaHeader);
      assert.match(qa.toml, /CODEX_HOME/);
      assert.match(qa.toml, language === 'ru' ? /отдельн/ : /separate|isolated/i);
      assert.match(qa.env, /KEYBOARD_HELPER_MCP_TOKEN/);
      assert.doesNotMatch([qa.toml, qa.env, qa.prompt].join(' '),
        /~\/\.codex|exit any|replace the existing|завершите|замените её/i);
      assert.equal(view.setupPresentation({ ...current, setup: setup(prodHeader) }, language, client).config, null);
      assert.equal(view.setupPresentation({ ...current, setup: current.setup + 'injected = true\n' }, language, client).config, null);
      if (client === 'wsl') {
        assert.match(qa.config, /WSLENV = "KEYBOARD_HELPER_MCP_TOKEN\/w"/);
        assert.match(qa.config, /\/usr\/bin\/wslpath/);
      }

      const normal = view.setupPresentation({ status, setup: setup(prodHeader), platform: 'windows' }, language, client);
      assert.equal(normal.config.split('\n')[0], prodHeader);
      assert.match(normal.toml, /keyboard_helper/);
    }
  }
});

test('QA journal describes local-only edits without changing ordinary sync captions', async () => {
  const { createHistory } = await import(historyImport);
  const revision = {
    target: { kind: 'note', uuid: '10000000-0000-4000-8000-000000000001' },
    undo_status: 'available', after: { lifecycle: 'live', fields: { title: 'Учебная правка' } },
  };
  const node = (tag, text) => {
    const element = new Element(tag);
    if (text != null) element.textContent = text;
    return element;
  };
  const testId = (element, id) => {
    element.dataset.testid = id;
    return element;
  };
  const find = (element, id) => element.dataset.testid === id ? element
    : element.children.map(child => find(child, id)).find(Boolean);
  for (const language of ['ru', 'en']) {
    for (const portableQa of [true, false]) {
      const root = node('main');
      root.closest = () => null;
      root.querySelector = () => null;
      globalThis.document = {};
      try {
        const history = createHistory(root, {
          language: () => language,
          portableQa: () => portableQa,
          node, testId,
          button: (label, id, action, { disabled = false } = {}) => {
            const result = testId(node('button', label), id);
            result.disabled = disabled;
            result.addEventListener('click', action);
            return result;
          },
          async invoke(command, args) {
            if (command === 'agent_list_operations') {
              assert.deepEqual(args, { before: null, limit: 20 });
              return JSON.stringify({ entries: [operation], unread_count: 1, storage_bytes: 123, next_before: null });
            }
            assert.equal(command, 'agent_get_operation');
            assert.deepEqual(args, { operationId: 'sample' });
            return JSON.stringify({ operation, revisions: [revision] });
          },
        });
        history.open();
        await flushed();
        const ordinary = language === 'ru' ? /Ожидает синхронизации/ : /Sync pending/;
        const local = language === 'ru' ? /Только в QA-сессии/ : /Only in this QA session/;
        assert.match(root.textContent, portableQa ? local : ordinary);
        assert.doesNotMatch(root.textContent, portableQa ? ordinary : local);
        find(root, 'history-entry').dispatch('click');
        await flushed();
        assert.match(root.textContent, portableQa ? local : ordinary);
        if (portableQa) assert.match(root.textContent, language === 'ru' ? /Синхронизации нет/ : /Sync is unavailable/);
        assert.equal(find(root, 'history-undo-operation')?.disabled, false);
        history.dispose();
      } finally {
        delete globalThis.document;
      }
    }
  }
});
