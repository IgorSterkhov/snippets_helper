import { call } from '../../tauri-api.js';
import { showToast } from '../../components/toast.js';
import { showModal } from '../../components/modal.js';
import { attachToolbar } from '../../components/md-toolbar.js';
import { el } from './index.js';
import { CARD_BG_PALETTE } from './tasks-css.js';
import { renderCheckboxes, loadCheckboxes, invalidateCheckboxCache, invalidateTaskLinkCache } from './card.js';
import { errorMessage } from '../../content-revisions.js';
import {
  discardTaskDraft,
  discardPartialTaskRecovery,
  discardUnsafeTaskDraft,
  markLinkField,
  markTaskField,
  mutateTaskAggregate,
  recoverUnsafeTaskDraftAsCopy,
  taskBaseline,
  taskEditingBlocked,
  taskFieldAlreadySaved,
  taskLinks,
  taskModel,
  taskRecoveryProgress,
  taskUnsafeDraft,
} from './task-editing.js';

// Per-session last-used copy mode: 'all' | 'unchecked' | 'checked'
let copyMode = 'all';

const COPY_MODES = [
  { id: 'all',       label: 'all',       icon: '📋', descr: 'Copy all' },
  { id: 'unchecked', label: '☐ undone',  icon: '☐',  descr: 'Copy unchecked' },
  { id: 'checked',   label: '☑ done',    icon: '☑',  descr: 'Copy checked' },
];

/**
 * Render the expanded editor body into `card` (after its head). All fields
 * save on blur / change; Delete button destroys the task; expand toggle
 * closes the editor.
 */
export function renderExpandedEditor(card, task, ctx) {
  task = taskModel(task.id, task);
  const body = el('div', { class: 'task-editor-body' });

  const unsafe = taskUnsafeDraft(task.id);
  if (unsafe) body.appendChild(buildUnsafeDraftActions(task, ctx, unsafe));
  if (taskEditingBlocked(task.id)) {
    card.appendChild(body);
    return;
  }

  // Title input
  const titleIn = document.createElement('input');
  titleIn.className = 'task-editor-title';
  titleIn.value = task.title || '';
  titleIn.placeholder = 'Task title';
  titleIn.addEventListener('input', () => markTaskField(task.id, 'title', titleIn.value));
  titleIn.addEventListener('blur', () => saveField('title', titleIn.value, task, ctx));
  body.appendChild(titleIn);

  // Category / Status / Pin row
  const metaRow = el('div', { class: 'task-editor-row' });

  metaRow.appendChild(el('span', { class: 'task-editor-label', text: 'Category' }));
  metaRow.appendChild(buildMetaDropdown('category', task, ctx));

  metaRow.appendChild(el('span', { class: 'task-editor-label', text: 'Status' }));
  metaRow.appendChild(buildMetaDropdown('status', task, ctx));

  const pinBtn = document.createElement('button');
  pinBtn.className = 'task-editor-btn';
  pinBtn.textContent = task.is_pinned ? '📌 Pinned' : '📍 Pin';
  pinBtn.addEventListener('click', async () => {
    const newVal = !task.is_pinned;
    if (await saveField('is_pinned', newVal, task, ctx)) {
      pinBtn.textContent = newVal ? '📌 Pinned' : '📍 Pin';
    }
  });
  metaRow.appendChild(pinBtn);

  body.appendChild(metaRow);

  // Tracker URL row
  const trackerRow = el('div', { class: 'task-editor-row' });
  trackerRow.appendChild(el('span', { class: 'task-editor-label', text: 'Tracker' }));
  const trackerIn = document.createElement('input');
  trackerIn.className = 'task-editor-input';
  trackerIn.placeholder = 'https://youtrack.example.com/issue/T-123';
  trackerIn.value = task.tracker_url || '';
  trackerIn.addEventListener('input', () => markTaskField(task.id, 'tracker_url', trackerIn.value || null));
  trackerIn.addEventListener('blur', () => saveField('tracker_url', trackerIn.value || null, task, ctx));
  trackerRow.appendChild(trackerIn);
  const openTrkBtn = document.createElement('button');
  openTrkBtn.className = 'task-editor-btn';
  openTrkBtn.textContent = '🎫 Open';
  openTrkBtn.addEventListener('click', async () => {
    const url = trackerIn.value.trim();
    if (!url) return;
    try {
      await call('open_url', { url });
    } catch (e) {
      showToast('Open failed: ' + e, 'error');
    }
  });
  trackerRow.appendChild(openTrkBtn);
  body.appendChild(trackerRow);

  // Links row
  const linksRow = el('div', { class: 'task-editor-row top' });
  linksRow.appendChild(el('span', { class: 'task-editor-label', text: 'Links', style: 'padding-top:6px;min-width:80px' }));
  const linksArea = el('div', { class: 'task-editor-links' });
  linksRow.appendChild(linksArea);
  body.appendChild(linksRow);
  loadAndRenderLinks(linksArea, task);

  // Color palette
  const colorRow = el('div', { class: 'task-editor-row' });
  colorRow.appendChild(el('span', { class: 'task-editor-label', text: 'Color' }));
  const palette = el('div', { class: 'task-editor-palette' });
  // Clear swatch
  const clearSw = el('div', { class: 'task-editor-swatch clear', title: 'Default' });
  if (!task.bg_color) clearSw.classList.add('selected');
  clearSw.addEventListener('click', async () => {
    if (await saveField('bg_color', null, task, ctx)) {
      ctx.onTaskReload && ctx.onTaskReload();
    }
  });
  palette.appendChild(clearSw);
  for (const c of CARD_BG_PALETTE.slice(1)) {
    const sw = document.createElement('div');
    sw.className = 'task-editor-swatch';
    sw.style.background = c.value;
    sw.title = c.name;
    if (task.bg_color === c.value) sw.classList.add('selected');
    sw.addEventListener('click', async () => {
      if (await saveField('bg_color', c.value, task, ctx)) {
        ctx.onTaskReload && ctx.onTaskReload();
      }
    });
    palette.appendChild(sw);
  }
  // Custom
  const customSw = el('div', { class: 'task-editor-swatch custom', title: 'Custom…' });
  customSw.addEventListener('click', () => {
    const inp = document.createElement('input');
    inp.type = 'color';
    inp.value = task.bg_color || '#161b22';
    inp.style.position = 'fixed';
    inp.style.left = '-9999px';
    document.body.appendChild(inp);
    inp.addEventListener('change', async () => {
      const saved = await saveField('bg_color', inp.value, task, ctx);
      inp.remove();
      if (saved) ctx.onTaskReload && ctx.onTaskReload();
    });
    inp.click();
    setTimeout(() => { if (inp.parentNode) inp.remove(); }, 30000);
  });
  palette.appendChild(customSw);
  colorRow.appendChild(palette);
  body.appendChild(colorRow);

  // Checkboxes (editable)
  const cbHeader = el('div', { style: 'display:flex;align-items:center;gap:8px;margin-bottom:4px' });
  const cbLabel = el('div', { class: 'task-editor-label', text: 'Checkboxes' });
  cbHeader.appendChild(cbLabel);

  // Copy-to-markdown split button
  cbHeader.appendChild(buildCopyMdButton(task));

  body.appendChild(cbHeader);
  const cbArea = el('div', { class: 'task-editor-cb-area' });
  body.appendChild(cbArea);

  (async () => {
    try {
      const items = await loadCheckboxes(task.id);
      cbArea.innerHTML = '';
      renderCheckboxes(cbArea, task, items, ctx, { editable: true });
    } catch (err) {
      cbArea.textContent = 'Load error: ' + err;
    }
  })();

  // Notes (Markdown)
  const notesLabel = el('div', { class: 'task-editor-label', text: 'Notes', style: 'margin-bottom:4px' });
  body.appendChild(notesLabel);
  const notesWrap = el('div', { class: 'task-editor-notes-toolbar-wrap' });
  const notesTa = document.createElement('textarea');
  notesTa.className = 'task-editor-notes';
  notesTa.value = task.notes_md || '';
  notesTa.placeholder = 'Markdown supported.';
  notesWrap.appendChild(notesTa);
  body.appendChild(notesWrap);
  attachToolbar(notesTa);
  notesTa.addEventListener('input', () => markTaskField(task.id, 'notes_md', notesTa.value));
  notesTa.addEventListener('blur', () => saveField('notes_md', notesTa.value, task, ctx));

  // Actions
  const actions = el('div', { class: 'task-editor-actions' });
  const discardBtn = document.createElement('button');
  discardBtn.className = 'task-editor-btn';
  discardBtn.textContent = 'Discard local draft';
  discardBtn.addEventListener('click', async () => {
    await discardTaskDraft(task.id);
    await (ctx.onTaskReload && ctx.onTaskReload());
  });
  actions.appendChild(discardBtn);
  const delBtn = document.createElement('button');
  delBtn.className = 'task-editor-btn danger';
  delBtn.textContent = 'Delete task';
  delBtn.addEventListener('click', () => onDeleteTask(task, ctx));
  actions.appendChild(delBtn);

  actions.appendChild(el('div', { class: 'spacer' }));

  const closeBtn = document.createElement('button');
  closeBtn.className = 'task-editor-btn';
  closeBtn.textContent = 'Close';
  closeBtn.addEventListener('click', () => ctx.onExpandToggle());
  actions.appendChild(closeBtn);

  body.appendChild(actions);

  card.appendChild(body);
}

function buildUnsafeDraftActions(task, ctx, unsafe) {
  const wrap = el('div', { class: 'task-editor-draft-recovery' });
  const partial = taskRecoveryProgress(task.id);
  wrap.appendChild(el('span', {
    text: partial
      ? `Recovery partially completed in retained task ${partial.targetUuid}. Retry continues that copy.`
      : 'A protected task draft belongs to another or unverifiable profile. It will not overwrite this task.',
  }));
  const compare = document.createElement('button');
  compare.className = 'task-editor-btn';
  compare.textContent = 'Compare';
  compare.addEventListener('click', () => {
    const current = taskModel(task.id, task);
    const draft = unsafe.draft?.snapshot?.model || {};
    const pre = document.createElement('pre');
    pre.style.cssText = 'white-space:pre-wrap;max-height:260px;overflow:auto;color:var(--text)';
    pre.textContent = [
      'Current saved task:',
      current.title || '(untitled)',
      current.notes_md || '',
      '',
      'Protected local draft:',
      draft.title || '(untitled)',
      draft.notes_md || '',
    ].join('\n');
    showModal({ title: 'Compare task draft', body: pre, confirmText: 'Close', onConfirm: () => true });
  });
  wrap.appendChild(compare);
  const recover = document.createElement('button');
  recover.className = 'task-editor-btn';
  recover.textContent = partial ? 'Retry partial recovery' : 'Recover as new task';
  recover.addEventListener('click', async () => {
    try {
      const recovered = await recoverUnsafeTaskDraftAsCopy(task.id);
      showToast('Recovered task draft as a new task', 'success');
      wrap.remove();
      await (ctx.onTaskReload && ctx.onTaskReload());
      return recovered;
    } catch (error) {
      showToast('Recovery failed: ' + errorMessage(error), 'error');
      const refreshed = taskUnsafeDraft(task.id);
      if (refreshed && wrap.isConnected) wrap.replaceWith(buildUnsafeDraftActions(task, ctx, refreshed));
      return null;
    }
  });
  wrap.appendChild(recover);
  if (partial) {
    const discardPartial = document.createElement('button');
    discardPartial.className = 'task-editor-btn danger';
    discardPartial.textContent = 'Discard partial copy';
    discardPartial.addEventListener('click', async () => {
      try {
        await discardPartialTaskRecovery(task.id);
        showToast('Partial recovered copy discarded', 'success');
        const refreshed = taskUnsafeDraft(task.id);
        if (refreshed && wrap.isConnected) wrap.replaceWith(buildUnsafeDraftActions(task, ctx, refreshed));
        await (ctx.onTaskReload && ctx.onTaskReload());
      } catch (error) {
        showToast('Discard failed: ' + errorMessage(error), 'error');
      }
    });
    wrap.appendChild(discardPartial);
  }
  if (!partial) {
    const discard = document.createElement('button');
    discard.className = 'task-editor-btn danger';
    discard.textContent = 'Discard protected draft';
    discard.addEventListener('click', async () => {
      if (discardUnsafeTaskDraft(task.id)) {
        wrap.remove();
        await (ctx.onTaskReload && ctx.onTaskReload());
      }
    });
    wrap.appendChild(discard);
  }
  return wrap;
}

// ── Meta dropdown (category / status inside expanded card) ───

function buildMetaDropdown(kind, task, ctx) {
  const items = kind === 'category' ? ctx.state.categories : ctx.state.statuses;
  const curId = kind === 'category' ? task.category_id : task.status_id;

  const dd = el('div', { class: 'tasks-dropdown' });
  const cur = items.find(x => x.id === curId);
  if (cur) {
    const dot = el('span', { class: 'tasks-dot' });
    dot.style.background = cur.color;
    dd.appendChild(dot);
    dd.appendChild(el('span', { text: cur.name }));
  } else {
    dd.appendChild(el('span', { text: '—', style: 'color:var(--text-muted);font-style:italic' }));
  }
  dd.appendChild(el('span', { class: 'tasks-dropdown-chevron', text: '▾' }));

  dd.addEventListener('click', (e) => {
    e.stopPropagation();
    // close any existing menu
    for (const m of document.querySelectorAll('.tasks-dropdown-menu')) m.remove();
    const menu = document.createElement('div');
    menu.className = 'tasks-dropdown-menu';
    // "None" item
    const noneItem = buildItem('—', null, curId == null, async () => {
      const field = kind === 'category' ? 'category_id' : 'status_id';
      if (await saveField(field, null, task, ctx)) {
        ctx.onTaskReload && ctx.onTaskReload();
      }
    });
    menu.appendChild(noneItem);
    for (const it of items) {
      const item = buildItem(it.name, it.color, String(it.id) === String(curId), async () => {
        const field = kind === 'category' ? 'category_id' : 'status_id';
        if (await saveField(field, it.id, task, ctx)) {
          ctx.onTaskReload && ctx.onTaskReload();
        }
      });
      menu.appendChild(item);
    }
    dd.appendChild(menu);

    const close = (ev) => {
      if (!menu.contains(ev.target)) {
        menu.remove();
        document.removeEventListener('click', close);
      }
    };
    setTimeout(() => document.addEventListener('click', close), 0);
  });

  return dd;
}

function buildItem(text, color, selected, onClick) {
  const item = document.createElement('div');
  item.className = 'tasks-dropdown-item';
  if (selected) item.classList.add('selected');
  if (color) {
    const dot = el('span', { class: 'tasks-dot' });
    dot.style.background = color;
    item.appendChild(dot);
  } else {
    item.appendChild(el('span', { text: '—', style: 'width:10px;color:var(--text-muted)' }));
  }
  item.appendChild(el('span', { text }));
  item.addEventListener('click', (e) => {
    e.stopPropagation();
    onClick();
    for (const m of document.querySelectorAll('.tasks-dropdown-menu')) m.remove();
  });
  return item;
}

// ── Links editor (expanded only) ─────────────────────────────

async function loadAndRenderLinks(area, task) {
  const links = taskLinks(task.id);
  const existing = new Map(
    Array.from(area.querySelectorAll(':scope > .task-editor-link-row[data-link-id]'))
      .map(row => [Number(row.dataset.linkId), row]),
  );
  const retained = new Set(links.map(link => Number(link.id)));
  // Remove obsolete siblings before positioning retained rows. Otherwise a
  // retained active row after a deleted sibling is moved with insertBefore,
  // which blurs the exact input node even though its identity is unchanged.
  for (const [id, row] of existing) {
    if (!retained.has(id)) row.remove();
  }
  let cursor = area.firstElementChild;
  for (const link of links) {
    let row = existing.get(Number(link.id));
    if (!row) row = buildLinkRow(link, task, () => loadAndRenderLinks(area, task));
    if (row !== cursor) area.insertBefore(row, cursor);
    cursor = row.nextElementSibling;
  }
  for (const child of Array.from(area.children)) {
    if (!child.matches('.task-editor-link-row, .task-editor-add-link')) child.remove();
  }

  let addBtn = area.querySelector(':scope > .task-editor-add-link');
  if (!addBtn) {
    addBtn = document.createElement('button');
    addBtn.className = 'task-editor-btn task-editor-add-link';
    addBtn.textContent = '+ Add link';
    addBtn.style.alignSelf = 'flex-start';
    addBtn.addEventListener('click', async () => {
      try {
        await mutateTaskAggregate(task.id, 'create_task_link', () => ({ taskId: task.id, url: '', label: null }));
        invalidateTaskLinkCache(task.id);
        loadAndRenderLinks(area, task);
      } catch (e) {
        showToast('Add failed: ' + errorMessage(e), 'error');
      }
    });
  }
  area.appendChild(addBtn);
}

function buildLinkRow(link, task, onReload) {
  const row = el('div', { class: 'task-editor-link-row' });
  row.dataset.linkId = String(link.id);

  row.appendChild(el('span', { class: 'task-drag-handle', text: '⋮⋮' }));

  const urlIn = document.createElement('input');
  urlIn.type = 'text';
  urlIn.className = 'task-editor-input url-in';
  urlIn.placeholder = 'https://…';
  urlIn.value = link.url || '';
  urlIn.addEventListener('input', () => markLinkField(task.id, link.id, 'url', urlIn.value));
  urlIn.addEventListener('blur', async () => {
    markLinkField(task.id, link.id, 'label', labelIn.value || null);
    try {
      await mutateTaskAggregate(task.id, 'update_task_link', (_entry, working) => {
        const current = working.links.find(item => Number(item.id) === Number(link.id));
        return { id: link.id, url: current?.url || '', label: current?.label ?? null };
      }, [`link.${link.id}.url`, `link.${link.id}.label`]);
      invalidateTaskLinkCache(task.id);
    } catch (e) {
      showToast('Save failed: ' + errorMessage(e), 'error');
    }
  });
  row.appendChild(urlIn);

  const labelIn = document.createElement('input');
  labelIn.type = 'text';
  labelIn.className = 'task-editor-input label-in';
  labelIn.placeholder = '(label — optional)';
  labelIn.value = link.label || '';
  labelIn.addEventListener('input', () => markLinkField(task.id, link.id, 'label', labelIn.value || null));
  labelIn.addEventListener('blur', async () => {
    markLinkField(task.id, link.id, 'url', urlIn.value);
    try {
      await mutateTaskAggregate(task.id, 'update_task_link', (_entry, working) => {
        const current = working.links.find(item => Number(item.id) === Number(link.id));
        return { id: link.id, url: current?.url || '', label: current?.label ?? null };
      }, [`link.${link.id}.url`, `link.${link.id}.label`]);
      invalidateTaskLinkCache(task.id);
    } catch (e) {
      showToast('Save failed: ' + errorMessage(e), 'error');
    }
  });
  row.appendChild(labelIn);

  const openBtn = document.createElement('button');
  openBtn.className = 'task-icon-btn';
  openBtn.title = 'Open';
  openBtn.textContent = '↗';
  openBtn.addEventListener('click', async (e) => {
    e.preventDefault();
    const url = urlIn.value.trim();
    if (!url) return;
    try {
      await call('open_url', { url });
    } catch (err) {
      showToast('Open failed: ' + err, 'error');
    }
  });
  row.appendChild(openBtn);

  const delBtn = document.createElement('button');
  delBtn.className = 'task-icon-btn';
  delBtn.title = 'Delete';
  delBtn.textContent = '🗑';
  delBtn.addEventListener('click', async () => {
    try {
      await mutateTaskAggregate(
        task.id,
        'delete_task_link',
        () => ({ id: link.id }),
        [`link.${link.id}.__item`],
      );
      invalidateTaskLinkCache(task.id);
      onReload();
    } catch (e) {
      showToast('Delete failed: ' + errorMessage(e), 'error');
    }
  });
  row.appendChild(delBtn);

  return row;
}

// ── Task-field update helper ─────────────────────────────────

function buildCopyMdButton(task) {
  const wrap = document.createElement('div');
  wrap.style.cssText = 'display:flex;border:1px solid var(--border);border-radius:4px;overflow:hidden';

  // Main copy button
  const btn = document.createElement('button');
  btn.className = 'task-editor-btn';
  btn.style.cssText = 'border:none;border-right:1px solid var(--border);border-radius:0;padding:2px 8px;font-size:11px;white-space:nowrap';
  btn.textContent = '📋 Copy';
  btn.title = `Copy checkboxes as markdown (${copyMode})`;
  btn.addEventListener('click', async (e) => {
    e.stopPropagation();
    await copyCheckboxesAsMd(task);
  });
  wrap.appendChild(btn);

  // Mode display + dropdown toggle
  const mode = COPY_MODES.find(m => m.id === copyMode) || COPY_MODES[0];
  const modeBtn = document.createElement('button');
  modeBtn.className = 'task-editor-btn';
  modeBtn.style.cssText = 'border:none;border-radius:0;padding:2px 6px;font-size:10px;color:var(--accent);display:flex;align-items:center;gap:2px;white-space:nowrap';
  modeBtn.innerHTML = `<span class="copy-mode-label">${mode.label}</span><span style="font-size:8px">▾</span>`;
  modeBtn.title = 'Select copy mode';
  modeBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    // Close any existing popover
    for (const p of document.querySelectorAll('.copy-mode-popover')) p.remove();
    if (modeBtn.querySelector('.copy-mode-popover')) return;

    const menu = document.createElement('div');
    menu.className = 'copy-mode-popover';
    menu.style.cssText = 'position:absolute;background:var(--bg-primary);border:1px solid var(--border);border-radius:6px;padding:4px;box-shadow:0 8px 24px rgba(0,0,0,0.5);z-index:200;min-width:180px';
    const rect = modeBtn.getBoundingClientRect();
    menu.style.top = (rect.bottom + 4) + 'px';
    menu.style.left = (rect.right - 180) + 'px';

    for (const m of COPY_MODES) {
      const item = document.createElement('div');
      item.style.cssText = 'display:flex;align-items:center;gap:8px;padding:5px 10px;border-radius:3px;cursor:pointer;font-size:11px;white-space:nowrap';
      if (m.id === copyMode) {
        item.style.color = 'var(--accent)';
        item.innerHTML = `<span style="font-size:10px">●</span> ${m.icon} ${m.descr}`;
      } else {
        item.style.color = 'var(--text)';
        item.innerHTML = `<span style="visibility:hidden;font-size:10px">●</span> ${m.icon} ${m.descr}`;
      }
      item.addEventListener('click', async () => {
        copyMode = m.id;
        modeBtn.querySelector('.copy-mode-label').textContent = m.label;
        btn.title = `Copy checkboxes as markdown (${copyMode})`;
        menu.remove();
      });
      menu.appendChild(item);
    }
    modeBtn.appendChild(menu);
    // Close on outside click
    setTimeout(() => {
      const close = (ev) => {
        if (!menu.contains(ev.target) && ev.target !== modeBtn) {
          menu.remove();
          document.removeEventListener('click', close);
        }
      };
      document.addEventListener('click', close);
    }, 0);
  });
  wrap.appendChild(modeBtn);

  return wrap;
}

async function copyCheckboxesAsMd(task) {
  try {
    const items = await loadCheckboxes(task.id, true);
    // Build tree, flatten in order, filter by mode
    const byId = new Map();
    items.forEach(it => byId.set(it.id, { ...it, children: [] }));
    const roots = [];
    for (const it of byId.values()) {
      if (it.parent_id != null && byId.has(it.parent_id)) {
        byId.get(it.parent_id).children.push(it);
      } else {
        roots.push(it);
      }
    }
    const sortFn = (a, b) => a.sort_order - b.sort_order;
    roots.sort(sortFn);
    for (const node of byId.values()) node.children.sort(sortFn);

    const flat = [];
    (function walk(nodes, depth) {
      for (const n of nodes) {
        flat.push({ text: n.text, checked: n.is_checked, depth });
        walk(n.children, depth + 1);
      }
    })(roots, 0);

    let filtered;
    if (copyMode === 'checked') {
      filtered = flat.filter(x => x.checked);
    } else if (copyMode === 'unchecked') {
      filtered = flat.filter(x => !x.checked);
    } else {
      filtered = flat;
    }

    if (filtered.length === 0) {
      showToast('Nothing to copy', 'info');
      return;
    }

    const md = filtered.map(x => {
      const indent = '  '.repeat(Math.min(3, x.depth));
      const mark = x.checked ? '[x]' : '[ ]';
      return `${indent}- ${mark} ${x.text}`;
    }).join('\n');

    await navigator.clipboard.writeText(md);
    showToast(`Copied ${filtered.length} item(s)`, 'success');
  } catch (err) {
    showToast('Copy failed: ' + err, 'error');
  }
}

async function saveField(field, value, task, ctx) {
  if (taskFieldAlreadySaved(task.id, field, value)) return true;
  markTaskField(task.id, field, value);
  const fields = ['title', 'category_id', 'status_id', 'is_pinned', 'bg_color', 'tracker_url', 'notes_md'];
  try {
    await mutateTaskAggregate(task.id, 'update_task', (_entry, working) => ({
      id: task.id,
      title: working.model.title || '',
      categoryId: working.model.category_id,
      statusId: working.model.status_id,
      isPinned: !!working.model.is_pinned,
      bgColor: working.model.bg_color,
      trackerUrl: working.model.tracker_url,
      notesMd: working.model.notes_md || '',
    }), fields.map(name => `model.${name}`));
    if (field === 'is_pinned') {
      await (ctx.onTaskReload && ctx.onTaskReload());
    }
    return true;
  } catch (e) {
    showToast('Save failed: ' + errorMessage(e), 'error');
    return false;
  }
}

async function onDeleteTask(task, ctx) {
  const frozen = {
    id: task.id,
    title: task.title || '(untitled)',
    revision: taskBaseline(task.id)?.revision,
  };
  const body = document.createElement('div');
  body.textContent = `Delete "${frozen.title}"?`;
  try {
    await showModal({
      title: 'Delete task',
      body,
      onConfirm: async () => {
        await call('delete_task', { id: frozen.id, expectedRevision: frozen.revision });
        invalidateCheckboxCache(frozen.id);
      },
    });
    showToast('Task deleted', 'success');
    ctx.onTaskReload && ctx.onTaskReload();
  } catch (_) { /* cancelled */ }
}

export { saveField };
