'use strict';
(() => {
  const marker = document.getElementById('session-marker');
  const samples = document.getElementById('samples');
  const status = document.getElementById('status');
  const settings = document.getElementById('open-settings');
  const kinds = new Map([['note', 'Заметка'], ['snippet', 'Сниппет'], ['task', 'Задача']]);
  const invoke = command => window.__TAURI__.core.invoke(command);
  let version = 0;
  let pending = 0;
  let queued = false;

  function node(tag, name, text) {
    const element = document.createElement(tag);
    if (name) element.className = name;
    if (text !== undefined) element.textContent = text;
    return element;
  }

  function bounded(text, limit) {
    return typeof text === 'string' && [...text].length <= limit;
  }

  function render(wire) {
    // At most four 100/300-character pairs. JSON control-character escapes
    // can use up to six characters each before decoding.
    if (typeof wire !== 'string' || wire.length > 10_000) throw Error();
    const data = JSON.parse(wire);
    if (typeof data?.marker !== 'string' || !/^[0-9a-f]{32}$/.test(data.marker) ||
        !Array.isArray(data.samples) || data.samples.length > 4) throw Error();
    const rows = data.samples.map(sample => {
      if (!sample || !kinds.has(sample.kind) || !bounded(sample.title, 100) ||
          !bounded(sample.text, 300) || typeof sample.truncated !== 'boolean') throw Error();
      const row = node('li');
      const content = node('div', 'content');
      content.append(node('h3', '', sample.title), node('p', 'body', sample.text));
      if (sample.truncated) content.append(node('span', 'truncated', 'Текст сокращён'));
      row.append(node('span', 'kind', kinds.get(sample.kind)), content);
      return row;
    });
    marker.textContent = data.marker.slice(0, 12);
    samples.replaceChildren(...rows);
    status.textContent = rows.length ? `Записей: ${rows.length}` : 'Учебных записей нет.';
  }

  async function load(request) {
    pending++;
    try {
      const wire = await invoke('qa_snapshot');
      if (request === version) {
        render(wire);
        // The native dashboard recognizes only this fixed readiness signal.
        document.title = 'Keyboard Helper QA';
      }
    } catch {
      if (request === version) status.textContent = 'Не удалось обновить записи. Нажмите «Обновить» ещё раз.';
    } finally {
      pending--;
      if (queued) {
        queued = false;
        void load(version);
      }
    }
  }

  function refresh() {
    version++;
    status.textContent = 'Загрузка записей…';
    // Keep at most two requests in flight, plus one coalesced refresh.
    if (pending >= 2) queued = true;
    else void load(version);
  }

  settings.addEventListener('click', async () => {
    if (settings.disabled) return;
    settings.disabled = true;
    try {
      await invoke('open_mcp_settings');
    } catch {
      status.textContent = 'Не удалось открыть настройки MCP. Попробуйте ещё раз.';
    } finally {
      settings.disabled = false;
    }
  });
  document.getElementById('refresh').addEventListener('click', refresh);
  window.addEventListener('focus', refresh);
  refresh();
})();
