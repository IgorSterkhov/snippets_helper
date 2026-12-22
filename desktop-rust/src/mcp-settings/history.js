// Bundled with the protected settings window; journal reads are explicit, not event-driven.
const COPY = {
  en: {
    title: 'Activity journal', settings: '← MCP settings', back: '← Activity list', refresh: 'Refresh',
    more: 'Load older', seen: 'Mark as seen', unread: 'Unread', storage: 'Local history',
    loading: 'Loading…', empty: 'No MCP changes yet. This journal remains available with access disabled.',
    agent: 'MCP client', user_undo: 'User undo', label: 'Untitled operation', units: 'Records',
    pending: 'Sync pending', paused: 'Sync paused', failed: 'Sync failed', completed: 'Sync pass complete',
    sync: 'Saved locally. Sync state describes a sync pass, not delivery of this particular change.',
    qaLocal: 'Only in this QA session', qaSync: 'Saved locally for this QA session. Sync is unavailable.',
    note: 'Note', snippet: 'Snippet', task: 'Task', checkbox: 'Checklist item', task_link: 'Task link',
    before: 'Before · undo restores this', after: 'After · recorded change', current: 'Current',
    live: 'Present', deleted: 'Deleted', absent: 'Did not exist', missing: 'Not available to display',
    lifecycle: 'Record state', unchanged: 'Unchanged fields',
    available: 'Can undo', conflict: 'Conflict · a later change prevents undo', undone: 'Undone',
    not_undoable: 'Cannot undo · no redo', unavailable: 'Cannot verify undo for this record',
    partial: 'Group undo is unavailable after an individual undo. Remaining eligible units can still be undone.',
    blocked: 'Group undo requires every unit to be eligible. No partial group changes will be applied.',
    undoRecord: 'Undo this record', undoOperation: 'Undo entire operation',
    confirm: 'Undo restores earlier content only if the selected records still match the saved change.',
    removes: 'Records created by this change will be deleted if still unchanged.',
    group: 'All units will be undone together, or none will be changed.',
    restored: 'Undo saved locally. It is recorded as a new activity.',
    error: 'Could not complete the journal request.',
    owner: 'If another app instance is managing this profile, retry from that instance.',
    stale: 'Refresh before attempting another undo.', copy: 'Copy error', copied: 'Copied',
  },
  ru: {
    title: 'Журнал изменений', settings: '← Настройки MCP', back: '← К списку', refresh: 'Обновить',
    more: 'Загрузить ещё', seen: 'Отметить просмотренными', unread: 'Непросмотренные', storage: 'Локальная история',
    loading: 'Загрузка…', empty: 'Изменений MCP ещё нет. Журнал доступен и при отключённом доступе.',
    agent: 'Клиент MCP', user_undo: 'Отмена пользователем', label: 'Операция без названия', units: 'Записей',
    pending: 'Ожидает синхронизации', paused: 'Синхронизация приостановлена', failed: 'Ошибка синхронизации', completed: 'Цикл синхронизации завершён',
    sync: 'Сохранено локально. Статус относится к циклу синхронизации, а не к отдельной записи.',
    qaLocal: 'Только в QA-сессии', qaSync: 'Сохранено локально, только для этой QA-сессии. Синхронизации нет.',
    note: 'Заметка', snippet: 'Сниппет', task: 'Задача', checkbox: 'Пункт чек-листа', task_link: 'Ссылка задачи',
    before: 'До · восстановится при отмене', after: 'После · записанное изменение', current: 'Сейчас',
    live: 'Существует', deleted: 'Удалена', absent: 'Не существовала', missing: 'Недоступно для просмотра',
    lifecycle: 'Состояние записи', unchanged: 'Неизменённые поля',
    available: 'Можно отменить', conflict: 'Конфликт · более позднее изменение не позволяет отменить', undone: 'Отменено',
    not_undoable: 'Отмена недоступна · повтора нет', unavailable: 'Не удалось проверить возможность отмены записи',
    partial: 'После одиночной отмены нельзя отменить всю операцию. Остальные доступные записи можно отменить по одной.',
    blocked: 'Для групповой отмены должны быть доступны все записи. Частичной групповой отмены не будет.',
    undoRecord: 'Отменить для этой записи', undoOperation: 'Отменить всю операцию',
    confirm: 'Отмена восстановит прежнее содержимое, только если выбранные записи не менялись с момента операции.',
    removes: 'Записи, созданные этой операцией, будут удалены, если они не изменились.',
    group: 'Все записи будут восстановлены вместе, либо ни одна не изменится.',
    restored: 'Отмена сохранена локально и записана в журнал как новая операция.',
    error: 'Не удалось выполнить запрос к журналу.',
    owner: 'Если профилем управляет другой экземпляр приложения, повторите действие в нём.',
    stale: 'Обновите данные перед новой попыткой отмены.', copy: 'Скопировать ошибку', copied: 'Скопировано',
  },
};
const FIELDS = {
  en: { title:'Title', name:'Name', content:'Content', value:'Value', notes_md:'Notes', description:'Description',
    links:'Links', url:'URL', text:'Text', label:'Label', is_pinned:'Pinned', is_checked:'Checked',
    parent_uuid:'Parent', folder_uuid:'Folder', task_uuid:'Task', category_uuid:'Category', status_uuid:'Status',
    sort_order:'Sort order', pinned_sort_order:'Pinned sort order', obsidian_note:'Obsidian note',
    bg_color:'Background', tracker_url:'Tracker URL' },
  ru: { title:'Заголовок', name:'Название', content:'Содержимое', value:'Значение', notes_md:'Заметки',
    description:'Описание', links:'Ссылки', url:'URL', text:'Текст', label:'Подпись', is_pinned:'Закреплено',
    is_checked:'Отмечено', parent_uuid:'Родитель', folder_uuid:'Папка', task_uuid:'Задача',
    category_uuid:'Категория', status_uuid:'Статус', sort_order:'Порядок', pinned_sort_order:'Порядок закрепления',
    obsidian_note:'Заметка Obsidian', bg_color:'Фон', tracker_url:'Ссылка в трекере' },
};

const key = target => `${target.kind}:${target.uuid}`;
const display = value => typeof value === 'string' ? value : JSON.stringify(value, null, 2);

export function createHistory(root, { invoke, language, node, button, testId, confirm, close, portableQa = () => false }) {
  let active = false, generation = 0, busy = false, stale = false, failure = null, restored = false;
  let selected = null, detail = null, page = null, listScroll = 0, seenThrough = 0;
  const t = () => COPY[language()];
  const scrollParent = () => root.closest('[data-mock-mcp-settings]') || document.scrollingElement;
  const focus = name => root.querySelector(`[data-testid=mcp-history-${name}]`)?.focus({ preventScroll: true });
  const action = (label, name, click, options) => button(label, `history-${name}`, click, options);
  const read = async (command, args) => JSON.parse(await invoke(command, args));
  const eligible = revision => revision.undo_status === 'available' && !revision.undone_by;
  const whole = operation => operation?.operation.source === 'agent' &&
    operation.revisions.length > 0 && operation.revisions.every(eligible);

  function meta(entry) {
    const stamp = entry.created_at;
    // SQLite history stores a naive UTC timestamp. Preserve ISO timestamps
    // that already carry a zone (including the browser mock's).
    const utc = /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(\.\d+)?$/.test(stamp)
      ? stamp.replace(' ', 'T') + 'Z' : stamp;
    const date = new Date(utc);
    const formatted = Number.isFinite(date.getTime()) ? date.toLocaleString(language(), {
      dateStyle: 'medium', timeStyle: 'medium',
    }) : entry.created_at;
    return node('span', [
      formatted, t()[entry.source] || entry.source,
      portableQa() ? t().qaLocal : (t()[entry.sync_status] || entry.sync_status),
      `${t().units}: ${entry.unit_count}`,
    ].join(' · '), 'mcp-journal-meta');
  }

  function renderError() {
    const { code, message } = failure;
    const text = [t().error, [code, message].filter(Boolean).join(': '),
      code === 'unavailable' ? t().owner : '', stale ? t().stale : ''].filter(Boolean).join('\n');
    const wrap = testId(node('div', null, 'mcp-journal-error'), 'history-error');
    const info = node('p', text);
    info.setAttribute('role', 'alert');
    const copy = action(t().copy, 'copy-error', async () => {
      try {
        await navigator.clipboard.writeText(text);
        copy.textContent = t().copied;
      } catch {
        const range = document.createRange();
        range.selectNodeContents(info);
        window.getSelection()?.removeAllRanges();
        window.getSelection()?.addRange(range);
      }
    });
    wrap.append(info, copy);
    return wrap;
  }

  // Compare exact field values; unchanged fields remain inspectable. Pair children
  // by kind/UUID so a removal or reorder cannot compare against a different row.
  function renderDiff(target, before, after, current, threeWay, parent = false) {
    const l = t();
    const columns = [['before', before], ['after', after]];
    if (threeWay) columns.push(['current', current]);
    const diff = node('div', null, 'mcp-diff');
    if (parent) {
      const label = after?.fields?.text ?? after?.fields?.label ?? before?.fields?.text ?? before?.fields?.label;
      diff.append(node('h4', [l[target.kind] || target.kind, label].filter(Boolean).join(' · ')));
      diff.append(node('code', target.uuid, 'mcp-muted'));
    }
    const row = (field, values, same) => {
      const wrapper = node('div', null, 'mcp-diff-field');
      wrapper.append(node('h4', field));
      columns.forEach(([column], index) => {
        const part = node('div', null, `mcp-diff-part mcp-${column}`);
        const gutter = !same && (column === 'before' ? '− ' : column === 'after' ? '+ ' : '');
        part.append(node('div', (gutter || '') + l[column], 'mcp-diff-label'));
        const value = values[index];
        part.append(value === undefined
          ? node('div', '—', 'mcp-muted')
          : node('pre', display(value)));
        wrapper.append(part);
      });
      return wrapper;
    };
    const states = columns.map(([column, snap]) =>
      snap ? (l[snap.lifecycle] || snap.lifecycle) : column === 'current' ? l.missing : l.absent);
    const unchanged = node('details', null, 'mcp-diff-unchanged');
    unchanged.append(node('summary', l.unchanged));
    const sameState = states.every(value => value === states[0]);
    (sameState ? unchanged : diff).append(row(l.lifecycle, states, sameState));
    const fields = new Set(columns.flatMap(([, snap]) => Object.keys(snap?.fields || {})));
    for (const field of fields) {
      const values = columns.map(([, snap]) => snap?.fields?.[field]);
      const expected = JSON.stringify(values[0]);
      const same = values.every(value => JSON.stringify(value) === expected);
      (same ? unchanged : diff).append(row(FIELDS[language()][field] || field, values, same));
    }
    if (unchanged.childElementCount > 1) diff.append(unchanged);
    const children = columns.map(([, snap]) => new Map((snap?.children || []).map(child => [key(child.target), child])));
    const childIds = new Set(children.flatMap(map => [...map.keys()]));
    for (const id of childIds) {
      const [old, next, live] = children.map(map => map.get(id));
      const target = (next || old || live).target;
      const child = renderDiff(target, old, next, live, threeWay, true);
      diff.append(child);
    }
    return diff;
  }

  function renderDetail() {
    const l = t();
    const section = testId(node('section', null, 'mcp-journal-detail'), 'history-detail');
    if (!detail) return section;
    const { operation, revisions } = detail;
    section.append(node('h2', operation.label || l.label), meta(operation),
      node('p', portableQa() ? l.qaSync : l.sync, 'mcp-muted'));
    const group = node('div', null, 'mcp-actions');
    group.append(action(l.undoOperation, 'undo-operation', () => reviewUndo(null),
      { disabled: busy || stale || !whole(detail), kind: 'danger' }));
    section.append(group);
    if (operation.source === 'agent' && !whole(detail)) {
      section.append(node('p', operation.undone_count ? l.partial : l.blocked, 'mcp-muted'));
    }
    for (const revision of revisions) {
      const item = testId(node('article', null, 'mcp-journal-unit'), 'history-revision');
      item.dataset.target = key(revision.target);
      const label = revision.after?.fields?.title || revision.after?.fields?.name;
      const kind = l[revision.target.kind] || revision.target.kind;
      item.append(node('h3', label ? `${kind} · ${label}` : kind), node('code', revision.target.uuid, 'mcp-muted'));
      const tools = node('div', null, 'mcp-actions');
      tools.append(node('strong', l[revision.undo_status] || l.unavailable, 'mcp-undo-state'));
      if (operation.source === 'agent') {
        tools.append(action(l.undoRecord, 'undo-record', () => reviewUndo(revision),
          { disabled: busy || stale || !eligible(revision), kind: 'danger' }));
      }
      item.append(tools, renderDiff(revision.target, revision.before, revision.after, revision.current,
        ['conflict', 'unavailable'].includes(revision.undo_status)));
      section.append(item);
    }
    return section;
  }

  function render() {
    if (!active) return;
    const l = t();
    const top = node('header', null, 'mcp-header');
    top.append(node('h1', l.title), action(l.settings, 'settings', () => {
      dispose();
      close();
    }, { disabled: busy && !!selected }));
    const controls = node('div', null, 'mcp-actions');
    if (selected) controls.append(action(l.back, 'back', back, { disabled: busy }));
    controls.append(action(l.refresh, 'refresh', () => selected ? loadDetail(selected) : loadPage(), { disabled: busy }));
    root.replaceChildren(top, controls);
    if (failure) root.append(renderError());
    if (restored) {
      const status = node('p', l.restored);
      status.setAttribute('role', 'status');
      root.append(status);
    }
    if (busy) {
      const status = node('p', l.loading, 'mcp-muted');
      status.setAttribute('role', 'status');
      root.append(status);
    }
    if (selected) {
      root.append(renderDetail());
    } else {
      const section = node('section', null, 'mcp-journal');
      if (page) {
        const bytes = page.storage_bytes;
        const storage = bytes < 1024 ? `${bytes} B` :
          `${new Intl.NumberFormat(language(), { maximumFractionDigits: 1 }).format(bytes / 1024)} KiB`;
        const header = node('div', null, 'mcp-header');
        const facts = node('p', `${l.unread}: ${page.unread_count} · ${l.storage}: ${storage}`, 'mcp-journal-meta');
        facts.setAttribute('role', 'status');
        header.append(facts, action(l.seen, 'mark-seen', markSeen,
          { disabled: busy || !page.unread_count || (page.entries[0]?.sequence || 0) <= seenThrough }));
        section.append(header);
        const rows = node('ul', null, 'mcp-journal-list');
        for (const entry of page.entries) {
          const item = node('li');
          const open = action('', 'entry', () => {
            listScroll = scrollParent()?.scrollTop || 0;
            restored = false;
            loadDetail(entry.operation_id);
            if (scrollParent()) scrollParent().scrollTop = 0;
          }, { disabled: busy });
          open.dataset.operationId = entry.operation_id;
          open.append(node('bdi', entry.label || l.label), meta(entry));
          item.append(open);
          rows.append(item);
        }
        section.append(rows);
        if (!page.entries.length) section.append(node('p', l.empty, 'mcp-muted'));
        if (page.next_before != null) section.append(action(l.more, 'more', () => loadPage(page.next_before), { disabled: busy }));
      }
      root.append(section);
    }
  }

  function focusedControl() {
    const active = document.activeElement;
    if (!active?.dataset.testid || !root.contains(active)) return null;
    return { id: active.dataset.testid, operation: active.dataset.operationId, unit: active.closest('[data-target]')?.dataset.target };
  }

  function restoreFocus(control) {
    if (!control) return;
    const next = [...root.querySelectorAll('[data-testid]')].find(el => !el.disabled &&
      el.dataset.testid === control.id && el.dataset.operationId === control.operation &&
      el.closest('[data-target]')?.dataset.target === control.unit);
    if (next) next.focus({ preventScroll: true });
    else focus('refresh');
  }

  async function run(work) {
    if (!active || busy) return;
    const control = focusedControl();
    failure = null;
    restored = false;
    const started = ++generation;
    const current = () => active && generation === started;
    busy = true;
    render();
    try { await work(current); }
    catch (reason) { if (current()) failure = { code: reason?.code, message: reason?.message || String(reason) }; }
    finally {
      if (current()) {
        const latestFocus = focusedControl() || (document.activeElement === document.body ? control : null);
        busy = false;
        render();
        restoreFocus(latestFocus);
      }
    }
  }

  function loadPage(before = null) {
    return run(async current => {
      const next = await read('agent_list_operations', { before, limit: 20 });
      if (!current()) return;
      if (before != null) next.entries = [...page.entries, ...next.entries];
      page = next;
    });
  }

  function markSeen() {
    const through = page?.entries[0]?.sequence;
    if (through == null || through <= seenThrough) return;
    run(async current => {
      const unread_count = await invoke('agent_mark_seen', { through });
      if (current()) {
        seenThrough = through;
        page = { ...page, unread_count };
      }
    });
  }

  async function freshDetail(operationId, current) {
    const next = await read('agent_get_operation', { operationId });
    if (!current() || selected !== operationId) return;
    if (next.operation.operation_id !== operationId) throw Error(t().stale);
    detail = next;
    stale = false;
    if (page) page.entries = page.entries.map(entry => entry.operation_id === operationId ? next.operation : entry);
  }

  async function loadDetail(operationId) {
    if (!active || busy) return;
    const opening = selected !== operationId;
    if (opening) detail = null;
    selected = operationId;
    stale = true;
    await run(current => freshDetail(operationId, current));
    if (active && opening && selected === operationId && !busy) focus('back');
  }

  function back() {
    if (busy) return;
    const operationId = selected;
    selected = null;
    detail = null;
    failure = null;
    render();
    [...root.querySelectorAll('[data-operation-id]')].find(el => el.dataset.operationId === operationId)?.focus({ preventScroll: true });
    if (scrollParent()) scrollParent().scrollTop = listScroll;
  }

  function reviewUndo(revision) {
    if (!active || busy || stale || !detail || (revision ? !eligible(revision) : !whole(detail))) return;
    const reviewed = detail;
    const operationId = selected;
    const target = revision?.target;
    const l = t();
    const removing = revision ? !revision.before : detail.revisions.some(unit => !unit.before);
    const prompt = node('div');
    prompt.append(node('p', reviewed.operation.label || l.label));
    if (target) {
      const label = revision.after?.fields?.title || revision.after?.fields?.name || '';
      prompt.append(node('p', [l[target.kind] || target.kind, label, target.uuid].filter(Boolean).join(' · ')));
    }
    prompt.append(node('p', [l.confirm, !target && l.group, removing && l.removes].filter(Boolean).join(' ')));
    confirm(target ? l.undoRecord : l.undoOperation, prompt, () => {
      if (!active || busy || stale || detail !== reviewed || selected !== operationId) return;
      stale = true;
      run(async current => {
        let error;
        try {
          await invoke(target ? 'agent_undo_record' : 'agent_undo_operation',
            target ? { operationId, target } : { operationId });
          if (current()) restored = true;
        } catch (reason) { error = reason; }
        if (!current()) return;
        try { await freshDetail(operationId, current); }
        catch (reason) { error ||= reason; }
        if (error) throw error;
      });
    });
  }

  function dispose() {
    active = false;
    generation++;
    busy = false;
    selected = detail = page = null;
    seenThrough = 0;
  }

  return {
    open() {
      active = true;
      if (scrollParent()) scrollParent().scrollTop = 0;
      loadPage();
      focus('settings');
    },
    dispose,
  };
}
