import { call } from '../../tauri-api.js';
import { showToast } from '../../components/toast.js';
import { installWrappedChipDnd } from '../../components/wrapped-chip-dnd.js';
import { el } from './index.js';
import { renderExpandedEditor } from './editor.js';
import { CARD_BG_PALETTE } from './tasks-css.js';
import { errorMessage } from '../../content-revisions.js';
import {
  checkboxRemovalKeys,
  loadTaskAggregate,
  markCheckboxField,
  markTaskIssue,
  mutateTaskAggregate,
  taskCheckboxes,
  taskEditingBlocked,
  taskEntry,
  taskIssue,
  taskLinks,
  taskModel,
} from './task-editing.js';

// In-memory cache of checkbox lists per task, to avoid round-trip on every
// render. Populated lazily as cards render.
const checkboxCache = new Map();
const taskLinkCache = new Map();

// Collapse state for checkbox rows. Persisted locally so frontend OTA reloads
// and normal app restarts do not expand every previously-collapsed branch.
const COLLAPSED_CHECKBOXES_SETTING_KEY = 'tasks_collapsed_checkbox_ids';
const collapsedNodes = new Map();
async function resetCollapseState() {
  collapsedNodes.clear();
  hiddenCompleted.clear();
  try {
    const raw = await call('get_setting', { key: COLLAPSED_CHECKBOXES_SETTING_KEY });
    const ids = JSON.parse(raw || '[]');
    if (Array.isArray(ids)) {
      for (const id of ids) {
        const n = Number(id);
        if (Number.isFinite(n)) collapsedNodes.set(n, true);
      }
    }
  } catch (e) {
    console.warn('[tasks] failed to restore collapsed checkbox state', e);
  }
}

// Per-task "hide completed checkboxes" toggle.  In-memory, resets on tab re-entry.
const hiddenCompleted = new Map();
// Timestamps for delayed hide: when a checkbox is checked while hiding mode
// is on, it lingers for HIDE_DELAY_MS before disappearing.  If unchecked
// before the delay expires, the timer is cancelled.
const HIDE_DELAY_MS = 8000;  // 8 seconds — enough to undo an accidental check
const checkedTimestamps = new Map();  // checkbox id → Date.now()

export function toggleHideCompleted(taskId) {
  const willHide = !isHidingCompleted(taskId);
  hiddenCompleted.set(taskId, willHide);
  if (willHide) {
    // Just turned hiding ON — clear stale timestamps so old completed
    // items disappear immediately, but new checks get the delay.
    checkedTimestamps.clear();
  }
}
export function isHidingCompleted(taskId) {
  if (!hiddenCompleted.has(taskId)) return true;
  return hiddenCompleted.get(taskId) === true;
}
export function recordCheckTimestamp(cbId) {
  checkedTimestamps.set(cbId, Date.now());
}
export function clearCheckTimestamp(cbId) {
  checkedTimestamps.delete(cbId);
}

export function invalidateCheckboxCache(taskId) {
  checkboxCache.delete(taskId);
}

export function invalidateTaskLinkCache(taskId) {
  taskLinkCache.delete(taskId);
}

export function invalidateAllCheckboxCache() {
  checkboxCache.clear();
  taskLinkCache.clear();
}

/**
 * Render a single task card. Returns the outer DOM node.
 *   renderCard(task, {
 *     expanded: bool,
 *     state,             // global tasks state
 *     onExpandToggle,    // () => void
 *     onTaskReload,      // () => void
 *   })
 */
export function renderCard(task, ctx) {
  task = taskModel(task.id, task);
  const card = el('div', { class: 'task-card' });
  card.dataset.taskId = String(task.id);
  if (ctx.expanded) card.classList.add('expanded');
  applyBgColor(card, task.bg_color);

  card.appendChild(buildHead(task, ctx));

  if (taskIssue(task.id)) {
    card.appendChild(el('div', { class: 'task-editor-conflict', text: taskIssue(task.id) }));
  }

  if (ctx.expanded) {
    renderExpandedEditor(card, task, ctx);
  } else if (taskEditingBlocked(task.id)) {
    card.appendChild(el('div', {
      class: 'task-card-body',
      text: 'Open this task to recover or discard its protected local draft before editing.',
    }));
  } else {
    card.appendChild(buildCollapsedBody(task, ctx));
  }

  return card;
}

function applyBgColor(card, hex) {
  if (!hex) return;
  // Overlay a 10% tint of `hex` over --bg-secondary via linear-gradient.
  const rgba = hexToRgba(hex, 0.10);
  if (rgba) {
    card.style.background = `linear-gradient(0deg, ${rgba}, ${rgba}), var(--bg-secondary)`;
  }
}

function hexToRgba(hex, alpha) {
  if (!hex || !hex.startsWith('#')) return null;
  const h = hex.slice(1);
  let r, g, b;
  if (h.length === 3) {
    r = parseInt(h[0] + h[0], 16);
    g = parseInt(h[1] + h[1], 16);
    b = parseInt(h[2] + h[2], 16);
  } else if (h.length === 6) {
    r = parseInt(h.slice(0, 2), 16);
    g = parseInt(h.slice(2, 4), 16);
    b = parseInt(h.slice(4, 6), 16);
  } else {
    return null;
  }
  return `rgba(${r}, ${g}, ${b}, ${alpha})`;
}

function buildHead(task, ctx) {
  const head = el('div', { class: 'task-card-head' });
  if (ctx.expanded) head.classList.add('no-border');

  // Drag-handle
  const handle = el('span', { class: 'task-drag-handle', text: '⋮⋮', title: 'Drag to reorder / drop on Category/Status' });
  handle.dataset.dragKind = 'card';
  handle.dataset.taskId = String(task.id);
  head.appendChild(handle);

  // Title
  const title = el('span', { class: 'task-title', text: task.title || '(untitled)' });
  title.addEventListener('click', () => ctx.onExpandToggle());
  head.appendChild(title);

  // Badges (not in expanded — editor has dropdowns instead)
  if (!ctx.expanded) {
    const cat = ctx.state.categories.find(c => c.id === task.category_id);
    if (cat) head.appendChild(buildBadge(cat));
    const st = ctx.state.statuses.find(s => s.id === task.status_id);
    if (st) head.appendChild(buildBadge(st));
  }

  // Pin marker (collapsed only)
  if (!ctx.expanded && task.is_pinned) {
    head.appendChild(el('span', { text: '📌', style: 'font-size:12px' }));
  }

  // Hide-completed toggle (eye icon).  Shows in both collapsed and expanded.
  (() => {
    const hiding = isHidingCompleted(task.id);
    const eye = document.createElement('button');
    eye.className = 'task-icon-btn task-hide-done-btn';
    eye.title = hiding ? 'Show completed items' : 'Hide completed items';
    eye.textContent = hiding ? '👁‍🗨' : '👁';
    if (hiding) eye.classList.add('active');
    eye.addEventListener('click', (e) => {
      e.stopPropagation();
      toggleHideCompleted(task.id);
      ctx.onTaskReload && ctx.onTaskReload();
    });
    head.appendChild(eye);
  })();

  // Expand / collapse button
  const expandBtn = document.createElement('button');
  expandBtn.className = 'task-icon-btn';
  expandBtn.title = ctx.expanded ? 'Collapse' : 'Expand';
  expandBtn.textContent = ctx.expanded ? '▲' : '▼';
  expandBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    ctx.onExpandToggle();
  });
  head.appendChild(expandBtn);

  return head;
}

function buildBadge(item) {
  const b = el('span', { class: 'task-badge' });
  const dot = el('span', { class: 'tasks-dot' });
  dot.style.background = item.color;
  b.appendChild(dot);
  b.appendChild(el('span', { text: item.name }));
  return b;
}

// Poll for a focus target after async DOM rebuild.  reloadTasks()
// is async (preloads checkboxes) but callers don't await it, so a
// single setTimeout may fire before the new DOM is ready.
export function focusAfterReload(selector, fallbackSelector) {
  const start = Date.now();
  const poll = () => {
    const el = document.querySelector(selector)
            || (fallbackSelector ? document.querySelector(fallbackSelector) : null);
    if (el) {
      if (el.contentEditable === 'true') {
        el.focus();
        const range = document.createRange();
        range.selectNodeContents(el);
        range.collapse(false);
        const sel = window.getSelection();
        sel.removeAllRanges();
        sel.addRange(range);
      } else if (el.scrollIntoView) {
        el.scrollIntoView({ block: 'center' });
      }
      return;
    }
    if (Date.now() - start < 3000) {
      setTimeout(poll, 40);
    }
  };
  setTimeout(poll, 30);
}

function getTextSelectionOffset(textEl) {
  const sel = window.getSelection();
  if (!sel || sel.rangeCount === 0) return null;
  const range = sel.getRangeAt(0);
  if (!range.collapsed || !textEl.contains(range.startContainer)) return null;

  const prefix = range.cloneRange();
  try {
    prefix.selectNodeContents(textEl);
    prefix.setEnd(range.startContainer, range.startOffset);
  } catch {
    return null;
  }
  return prefix.toString().length;
}

function placeCaret(textEl, atEnd = false) {
  textEl.focus();
  const range = document.createRange();
  range.selectNodeContents(textEl);
  range.collapse(!atEnd);
  const sel = window.getSelection();
  sel.removeAllRanges();
  sel.addRange(range);
}

function focusVisibleCheckboxNeighbor(textEl, direction) {
  const row = textEl.closest('.tcb-item');
  const container = row ? row.parentElement : null;
  if (!row || !container) return false;

  const rows = Array.from(container.querySelectorAll(':scope > .tcb-item'));
  const idx = rows.indexOf(row);
  const delta = direction === 'previous' ? -1 : 1;
  const targetRow = rows[idx + delta];
  const targetText = targetRow?.querySelector('.tcb-text[contenteditable="true"]');
  if (!targetText) return false;

  placeCaret(targetText, false);
  return true;
}

// ── Collapsed body (checkbox list only) ──────────────────────

function buildCollapsedBody(task, ctx) {
  const body = el('div', { class: 'task-card-body' });

  // Dynamic max-height based on setting (default 10 items × 26px).
  applyMaxHeight(body);

  // Render synchronously if data is cached (preloaded by renderTaskList),
  // otherwise show placeholder and load asynchronously.  Synchronous render
  // is critical for grid layout — WebView2 does not reflow grid rows when
  // card content changes after first paint.
  if (checkboxCache.has(task.id)) {
    renderCheckboxes(body, task, checkboxCache.get(task.id), ctx, { editable: true });
    renderCollapsedLinkShelf(body, task, ctx);
  } else {
    const ph = el('div', { text: '…', style: 'padding:8px 12px;color:var(--text-muted);font-style:italic' });
    body.appendChild(ph);
    loadCheckboxes(task.id).then((items) => {
      body.innerHTML = '';
      renderCheckboxes(body, task, items, ctx, { editable: true });
      renderCollapsedLinkShelf(body, task, ctx);
    }).catch((e) => {
      body.innerHTML = '';
      body.appendChild(el('div', { text: 'Load error: ' + e, style: 'padding:8px 12px;color:var(--danger)' }));
    });
  }

  return body;
}

function renderCollapsedLinkShelf(body, task, ctx) {
  const settings = ctx.state?.collapsedLinks || {};
  if (!settings.enabled) return;

  const cached = taskLinkCache.get(task.id);
  if (cached) {
    appendCollapsedLinkShelf(body, task, ctx, cached);
    return;
  }

  loadTaskLinks(task.id).then((links) => {
    if (!body.isConnected || body.querySelector('.task-link-shelf')) return;
    appendCollapsedLinkShelf(body, task, ctx, links);
  }).catch((e) => {
    console.warn('[tasks] failed to load collapsed links', e);
  });
}

function appendCollapsedLinkShelf(body, task, ctx, links) {
  if (body.querySelector('.task-link-shelf')) return;
  const trackerUrl = String(task.tracker_url || '').trim();
  const visibleLinks = (links || []).filter(link => String(link.url || '').trim());
  if (!trackerUrl && !visibleLinks.length) return;

  const settings = ctx.state?.collapsedLinks || {};
  const shelf = el('div', { class: 'task-link-shelf' });
  shelf.style.setProperty('--task-link-chip-color', normalizeChipColor(settings.color));

  if (trackerUrl) {
    const trackerChip = buildCollapsedLinkChip({
      label: 'Tracker',
      url: trackerUrl,
      marker: settings.marker || '◈',
      className: 'task-link-chip-tracker',
      onOpenError: 'Open tracker failed: ',
    });
    shelf.appendChild(trackerChip);
  }

  for (const link of visibleLinks) {
    const chip = buildCollapsedLinkChip({
      label: linkLabel(link),
      url: link.url,
      marker: settings.marker || '◈',
      onOpenError: 'Open link failed: ',
    });
    chip.dataset.linkId = String(link.id);
    shelf.appendChild(chip);
  }

  if (visibleLinks.length > 1) {
    installWrappedChipDnd(shelf, {
      chipSelector: '.task-link-chip[data-link-id]',
      datasetKey: 'linkId',
      placeholderClass: 'task-link-chip-placeholder',
      sourceClass: 'task-link-chip-source',
      onReorder: async (ids) => {
        try {
          await mutateTaskAggregate(task.id, 'reorder_task_links', () => ({ taskId: task.id, ids }));
          taskLinkCache.delete(task.id);
          return true;
        } catch (e) {
          showToast('Link reorder failed: ' + errorMessage(e), 'error');
          return false;
        }
      },
    });
  }

  const anchor = Array.from(body.children)
    .find(child => child.classList.contains('tcb-item') || child.classList.contains('tcb-add'))
    || body.firstChild;
  body.insertBefore(shelf, anchor);
}

function buildCollapsedLinkChip({ label, url, marker, className = '', onOpenError }) {
  const chip = document.createElement('button');
  chip.type = 'button';
  chip.className = ['task-link-chip', className].filter(Boolean).join(' ');
  chip.title = url;
  chip.innerHTML = `
    <span class="task-link-chip-marker">${escapeHtml(marker)}</span>
    <span class="task-link-chip-label">${escapeHtml(label)}</span>
  `;
  chip.addEventListener('click', async (e) => {
    e.stopPropagation();
    e.preventDefault();
    if (chip.dataset.dragSuppressClick === '1') return;
    try {
      await call('open_url', { url });
    } catch (err) {
      showToast(onOpenError + err, 'error');
    }
  });
  return chip;
}

async function applyMaxHeight(body) {
  let maxItems = 10;
  try {
    const s = await call('get_setting', { key: 'tasks_card_max_checkboxes' });
    if (s) maxItems = Math.max(3, parseInt(s, 10) || 10);
  } catch { /* default */ }
  // approx 26px per row.
  body.style.maxHeight = (maxItems * 26 + 12) + 'px';
}

// ── Checkbox list rendering ──────────────────────────────────

/**
 * Build a nested checkbox list into `target`. `items` is a flat array
 * (from DB); we re-nest by parent_id. Renders with optional inline edit.
 *
 *   renderCheckboxes(targetDiv, task, items, ctx, { editable: bool })
 */
export function renderCheckboxes(target, task, items, ctx, opts = {}) {
  const { editable } = opts;
  // Build tree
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
  // Sort at each level
  const sortFn = (a, b) => a.sort_order - b.sort_order;
  roots.sort(sortFn);
  for (const node of byId.values()) node.children.sort(sortFn);

  // When "hide completed" is on, prune fully-completed subtrees that
  // have been checked longer than HIDE_DELAY_MS.  Recently-checked items
  // linger so the user can undo an accidental check.
  let visibleRoots = roots;
  if (isHidingCompleted(task.id)) {
    const now = Date.now();
    const canHide = (node) => {
      if (!node.is_checked) return false;
      const ts = checkedTimestamps.get(node.id);
      // Hide if no timestamp (was already checked before hiding was
      // turned on) or the delay has elapsed.
      if (ts && now - ts < HIDE_DELAY_MS) return false;
      for (const c of node.children) {
        if (!canHide(c)) return false;
      }
      return true;
    };
    // Recursively filter children
    const filterChildren = (nodes) => {
      const out = [];
      for (const n of nodes) {
        if (canHide(n)) continue;
        n.children = filterChildren(n.children);
        out.push(n);
      }
      return out;
    };
    visibleRoots = filterChildren(roots);
  }

  function renderNode(node, depth) {
    const row = buildCheckboxRow(node, task, ctx, depth, { editable });

    // Update arrow based on collapse state
    const arrow = row.querySelector('.tcb-arrow');
    const collapsed = isCollapsed(node.id);
    if (arrow) {
      arrow.textContent = collapsed ? '▶' : '▼';
    }
    // Highlight collapsed parents
    if (collapsed && node.children.length > 0) {
      row.classList.add('collapsed-parent');
      // Counter badge
      const { checked, total } = countDescendants(node.id, items);
      const badge = el('span', { class: 'tcb-collapse-counter' });
      badge.textContent = `${checked}/${total}`;
      row.appendChild(badge);
    }

    target.appendChild(row);

    if (!collapsed) {
      for (const c of node.children) renderNode(c, depth + 1);
    }
  }
  for (const r of visibleRoots) renderNode(r, 0);

  // "+ Add item…" as last row
  const add = el('div', { class: 'tcb-add' });
  add.innerHTML = '<span>➕</span><span>Add item…</span>';
  add.addEventListener('click', async (e) => {
    e.stopPropagation();
    try {
      await mutateTaskAggregate(task.id, 'create_task_checkbox', () => ({ taskId: task.id, parentId: null, text: '' }));
      invalidateCheckboxCache(task.id);
      await (ctx.onTaskReload && ctx.onTaskReload());
    } catch (err) {
      showToast('Add failed: ' + errorMessage(err), 'error');
    }
  });
  target.appendChild(add);
}

function buildCheckboxRow(node, task, ctx, depth, { editable }) {
  const depthSafe = Math.min(3, depth);
  const row = el('div', { class: 'tcb-item depth-' + depthSafe });
  row.dataset.cbId = String(node.id);
  row.dataset.cbDepth = String(depthSafe);

  // drag handle
  const handle = el('span', { class: 'tcb-handle', text: '⋮⋮', title: 'Drag to reorder' });
  handle.dataset.dragKind = 'checkbox';
  handle.dataset.cbId = String(node.id);
  handle.dataset.taskId = String(task.id);
  row.appendChild(handle);

  // Collapse/expand arrow — only for nodes that have children
  if (node.children && node.children.length > 0) {
    const arrow = el('span', { class: 'tcb-arrow' });
    arrow.textContent = '▶';  // default; updated in renderNode
    arrow.title = 'Click to collapse/expand children. Ctrl+Click text for recursive.';
    arrow.addEventListener('click', async (e) => {
      e.stopPropagation();
      await toggleCollapse(node.id);
      ctx.onTaskReload && ctx.onTaskReload();
    });
    row.appendChild(arrow);
  } else {
    // Spacer so text aligns for leaf nodes
    const spacer = el('span', { class: 'tcb-arrow', style: 'visibility:hidden' });
    row.appendChild(spacer);
  }

  // checkbox
  const cb = document.createElement('input');
  cb.type = 'checkbox';
  cb.checked = !!node.is_checked;
  cb.addEventListener('change', async () => {
    markCheckboxField(task.id, node.id, 'is_checked', cb.checked);
    try {
      await mutateTaskAggregate(task.id, 'update_task_checkbox', (_entry, working) => {
        const current = working.checkboxes.find(item => Number(item.id) === Number(node.id));
        return { id: node.id, text: current?.text || '', isChecked: !!current?.is_checked };
      }, [`checkbox.${node.id}.is_checked`]);
      invalidateCheckboxCache(task.id);
      // visual flip without full reload
      textEl.classList.toggle('checked', cb.checked);
      node.is_checked = cb.checked;
      // Delayed hide: if hiding mode is on and item was just checked,
      // schedule a reload after HIDE_DELAY_MS so it lingers briefly.
      if (cb.checked && isHidingCompleted(task.id)) {
        recordCheckTimestamp(node.id);
        setTimeout(() => {
          // Only reload if still hiding and item hasn't been unchecked
          // in the meantime (timestamp still present).
          if (isHidingCompleted(task.id) && checkedTimestamps.has(node.id)) {
            ctx.onTaskReload && ctx.onTaskReload();
          }
        }, HIDE_DELAY_MS);
      } else {
        clearCheckTimestamp(node.id);
      }
    } catch (err) {
      showToast('Update failed: ' + errorMessage(err), 'error');
    }
  });
  row.appendChild(cb);

  // text — contenteditable <div> so long labels wrap instead of
  // scrolling horizontally (an <input type=text> doesn't wrap).
  let textEl;
  if (editable) {
    textEl = document.createElement('div');
    textEl.className = 'tcb-text';
    textEl.contentEditable = 'true';
    textEl.spellcheck = false;
    textEl.textContent = node.text;
    if (cb.checked) textEl.classList.add('checked');

    let committedText = node.text;
    const readText = () => textEl.textContent.replace(/\r/g, '');
    const commit = async () => {
      const newText = readText();
      if (newText === committedText) return true;
      markCheckboxField(task.id, node.id, 'text', newText);
      try {
        await mutateTaskAggregate(task.id, 'update_task_checkbox', (_entry, working) => {
          const current = working.checkboxes.find(item => Number(item.id) === Number(node.id));
          return { id: node.id, text: current?.text || '', isChecked: !!current?.is_checked };
        }, [`checkbox.${node.id}.text`]);
        invalidateCheckboxCache(task.id);
        node.text = newText;
        committedText = newText;
        return true;
      } catch (err) {
        showToast('Save failed: ' + errorMessage(err), 'error');
        return false;
      }
    };
    textEl.addEventListener('input', () => {
      markCheckboxField(task.id, node.id, 'text', readText());
    });
    textEl.addEventListener('blur', commit);

    // Ctrl+Click on text = recursive collapse/expand all descendants
    textEl.addEventListener('click', async (e) => {
      if (e.ctrlKey || e.metaKey) {
        e.preventDefault();
        const items = await loadCheckboxes(task.id);
        const collapsed = !isCollapsed(node.id);
        await collapseRecursive(node.id, collapsed, items);
        ctx.onTaskReload && ctx.onTaskReload();
      }
    });

    // Keyboard: Enter = new item (same parent); Tab = indent; Shift+Tab = outdent.
    textEl.addEventListener('keydown', async (e) => {
      if (e.key === 'ArrowUp') {
        const offset = getTextSelectionOffset(textEl);
        if (offset === 0 && focusVisibleCheckboxNeighbor(textEl, 'previous')) {
          e.preventDefault();
        }
      } else if (e.key === 'ArrowDown') {
        const offset = getTextSelectionOffset(textEl);
        if (offset === readText().length && focusVisibleCheckboxNeighbor(textEl, 'next')) {
          e.preventDefault();
        }
      } else if (e.key === 'Enter' && !e.shiftKey) {
        e.preventDefault();
        if (!(await commit())) return;
        try {
          const created = await createCheckboxSiblingAfter(task, node);
          ctx.onTaskReload && ctx.onTaskReload();
          // Focus new row after async re-render.
          focusAfterReload(`[data-cb-id="${created.id}"] .tcb-text[contenteditable="true"]`);
        } catch (err) {
          showToast('New item failed: ' + err, 'error');
        }
      } else if (e.key === 'Tab' && !e.shiftKey) {
        e.preventDefault();
        if (!(await commit())) return;
        const savedId = node.id;
        await nestUnderPrev(task, node, ctx);
        focusAfterReload(`[data-cb-id="${savedId}"] .tcb-text[contenteditable="true"]`);
      } else if (e.key === 'Tab' && e.shiftKey) {
        e.preventDefault();
        if (!(await commit())) return;
        const savedId = node.id;
        await outdent(task, node, ctx);
        focusAfterReload(`[data-cb-id="${savedId}"] .tcb-text[contenteditable="true"]`);
      } else if (e.key === 'Backspace' && readText() === '') {
        e.preventDefault();
        // Find fallback focus target before deletion
        const row = textEl.closest('.tcb-item');
        const container = row ? row.parentElement : null;
        let fallbackId = null;
        if (container) {
          const rows = Array.from(container.querySelectorAll(':scope > .tcb-item'));
          const idx = rows.indexOf(row);
          if (idx > 0) {
            fallbackId = Number(rows[idx - 1].dataset.cbId);
          } else if (node.parent_id != null) {
            fallbackId = node.parent_id;
          } else if (idx < rows.length - 1) {
            fallbackId = Number(rows[idx + 1].dataset.cbId);
          }
        }
        try {
          await mutateTaskAggregate(
            task.id,
            'delete_task_checkbox',
            () => ({ id: node.id }),
            checkboxRemovalKeys(task.id, node.id),
          );
          invalidateCheckboxCache(task.id);
          await (ctx.onTaskReload && ctx.onTaskReload());
          // Restore focus after async DOM rebuild
          if (fallbackId != null) {
            focusAfterReload(
              `[data-cb-id="${fallbackId}"] .tcb-text[contenteditable="true"]`,
              `[data-cb-id="${fallbackId}"]`
            );
          }
        } catch (err) {
          showToast('Delete failed: ' + errorMessage(err), 'error');
        }
      }
    });
  } else {
    textEl = el('span', { class: 'tcb-text', text: node.text });
    if (cb.checked) textEl.classList.add('checked');
  }
  row.appendChild(textEl);

  // Delete button (editable only)
  if (editable) {
    const del = document.createElement('button');
    del.className = 'tcb-delete';
    del.type = 'button';
    del.title = 'Delete';
    del.textContent = '✕';
    del.addEventListener('click', async () => {
      try {
        await mutateTaskAggregate(
          task.id,
          'delete_task_checkbox',
          () => ({ id: node.id }),
          checkboxRemovalKeys(task.id, node.id),
        );
        invalidateCheckboxCache(task.id);
        await (ctx.onTaskReload && ctx.onTaskReload());
      } catch (err) {
        showToast('Delete failed: ' + errorMessage(err), 'error');
      }
    });
    row.appendChild(del);
  }

  return row;
}

async function createCheckboxSiblingAfter(task, node) {
  const parentId = node.parent_id ?? null;
  const { result: created } = await mutateTaskAggregate(task.id, 'create_task_checkbox', () => ({
    taskId: task.id, parentId, text: '',
  }));

  let items = taskCheckboxes(task.id);
  const createdId = Number(created.id);
  const currentId = Number(node.id);
  if (!items.some(x => Number(x.id) === createdId)) {
    items = [
      ...items,
      {
        ...created,
        task_id: task.id,
        parent_id: parentId,
        sort_order: Number(created.sort_order) || 0,
      },
    ];
  }

  const sameParent = (item) => (item.parent_id ?? null) === parentId;
  const siblings = items
    .filter(x => sameParent(x) && x.sync_status !== 'deleted')
    .sort((a, b) => (Number(a.sort_order) || 0) - (Number(b.sort_order) || 0) || Number(a.id) - Number(b.id));
  const ordered = siblings.filter(x => Number(x.id) !== createdId);
  const currentIdx = ordered.findIndex(x => Number(x.id) === currentId);

  if (currentIdx >= 0) {
    ordered.splice(currentIdx + 1, 0, {
      ...created,
      id: createdId,
      parent_id: parentId,
    });
    try {
      await mutateTaskAggregate(task.id, 'reorder_task_checkboxes', () => ({
        taskId: task.id,
        entries: ordered.map((item, index) => ({
          id: Number(item.id), parent_id: parentId, sort_order: index,
        })),
      }));
    } catch (error) {
      markTaskIssue(task.id, 'The item was created, but positioning it failed: ' + errorMessage(error));
      throw error;
    }
  }

  invalidateCheckboxCache(task.id);
  return created;
}

async function nestUnderPrev(task, node, ctx) {
  // Find previous sibling (same parent).
  const items = taskCheckboxes(task.id);
  const siblings = items
    .filter(x => x.parent_id === node.parent_id)
    .sort((a, b) => a.sort_order - b.sort_order);
  const idx = siblings.findIndex(x => x.id === node.id);
  if (idx <= 0) return; // no previous sibling
  const prev = siblings[idx - 1];
  // Compute new depth: depth(prev) + 1 must be ≤ 3.
  const depthPrev = await chainDepth(prev.id, items);
  if (depthPrev + 1 > 3) {
    showToast('Max nesting depth is 3', 'info');
    return;
  }
  try {
    await mutateTaskAggregate(task.id, 'reorder_task_checkboxes', () => ({
      taskId: task.id,
      entries: [{ id: node.id, parent_id: prev.id, sort_order: 9999 }],
    }));
    if (isCollapsed(prev.id)) {
      collapsedNodes.delete(prev.id);
      await persistCollapseState();
    }
    invalidateCheckboxCache(task.id);
    await (ctx.onTaskReload && ctx.onTaskReload());
  } catch (err) {
    showToast('Nest failed: ' + errorMessage(err), 'error');
  }
}

async function outdent(task, node, ctx) {
  if (node.parent_id == null) return; // already root
  const items = taskCheckboxes(task.id);
  const parent = items.find(x => x.id === node.parent_id);
  const newParent = parent ? parent.parent_id : null;

  // Place the outdented item right after its former parent among the
  // new parent's children.  Shift siblings at or past the target up
  // by one so sort_order never collides.
  const siblings = items
    .filter(x => x.parent_id === newParent)
    .sort((a, b) => a.sort_order - b.sort_order);
  let targetOrder;
  const parentIdx = siblings.findIndex(x => x.id === node.parent_id);
  if (parentIdx >= 0) {
    targetOrder = siblings[parentIdx].sort_order + 1;
  } else {
    targetOrder = siblings.length > 0 ? siblings[siblings.length - 1].sort_order + 1 : 0;
  }

  const entries = [{ id: node.id, parent_id: newParent, sort_order: targetOrder }];
  for (const sib of siblings) {
    if (sib.sort_order >= targetOrder && sib.id !== node.id) {
      entries.push({ id: sib.id, parent_id: newParent, sort_order: sib.sort_order + 1 });
    }
  }

  try {
    await mutateTaskAggregate(task.id, 'reorder_task_checkboxes', () => ({ taskId: task.id, entries }));
    invalidateCheckboxCache(task.id);
    await (ctx.onTaskReload && ctx.onTaskReload());
  } catch (err) {
    showToast('Outdent failed: ' + errorMessage(err), 'error');
  }
}

async function chainDepth(id, items) {
  const byId = new Map(items.map(x => [x.id, x]));
  let depth = 0;
  let cur = id;
  while (cur != null && depth < 10) {
    const n = byId.get(cur);
    if (!n || n.parent_id == null) break;
    cur = n.parent_id;
    depth += 1;
  }
  return depth;
}

// ── Checkbox data loader ─────────────────────────────────────

async function loadCheckboxes(taskId, force = false) {
  const existing = taskEntry(taskId);
  if (existing) return taskCheckboxes(taskId);
  if (!force && checkboxCache.has(taskId)) {
    return checkboxCache.get(taskId);
  }
  await loadTaskAggregate({ id: taskId }, { force: true });
  const items = taskCheckboxes(taskId);
  checkboxCache.set(taskId, items);
  return items;
}

export async function loadTaskLinks(taskId, force = false) {
  const existing = taskEntry(taskId);
  if (existing) return taskLinks(taskId);
  if (!force && taskLinkCache.has(taskId)) {
    return taskLinkCache.get(taskId);
  }
  await loadTaskAggregate({ id: taskId }, { force: true });
  const links = taskLinks(taskId);
  taskLinkCache.set(taskId, links);
  return links;
}

function isCollapsed(id) {
  return collapsedNodes.get(id) === true;
}

async function toggleCollapse(id) {
  if (collapsedNodes.get(id)) {
    collapsedNodes.delete(id);
  } else {
    collapsedNodes.set(id, true);
  }
  await persistCollapseState();
}

async function collapseRecursive(id, collapsed, items) {
  applyCollapseRecursive(id, collapsed, items);
  await persistCollapseState();
}

function applyCollapseRecursive(id, collapsed, items) {
  const children = items.filter(x => x.parent_id === id);
  if (collapsed) {
    collapsedNodes.set(id, true);
  } else {
    collapsedNodes.delete(id);
  }
  for (const child of children) {
    applyCollapseRecursive(child.id, collapsed, items);
  }
}

async function persistCollapseState() {
  const ids = Array.from(collapsedNodes.entries())
    .filter(([, collapsed]) => collapsed === true)
    .map(([id]) => Number(id))
    .filter(Number.isFinite)
    .sort((a, b) => a - b);
  try {
    await call('set_setting', {
      key: COLLAPSED_CHECKBOXES_SETTING_KEY,
      value: JSON.stringify(ids),
    });
  } catch (e) {
    console.warn('[tasks] failed to persist collapsed checkbox state', e);
  }
}

function countDescendants(id, items) {
  // Returns { checked: number, total: number } for all recursive descendants
  const byParent = new Map();
  for (const it of items) {
    const pid = it.parent_id;
    if (pid == null) continue;
    if (!byParent.has(pid)) byParent.set(pid, []);
    byParent.get(pid).push(it);
  }
  let checked = 0, total = 0;
  const stack = [id];
  while (stack.length) {
    const cur = stack.pop();
    const kids = byParent.get(cur);
    if (!kids) continue;
    for (const k of kids) {
      total++;
      if (k.is_checked) checked++;
      stack.push(k.id);
    }
  }
  return { checked, total };
}

function linkLabel(link) {
  const explicit = String(link.label || '').trim();
  if (explicit) return explicit;
  const url = String(link.url || '').trim();
  if (!url) return '(link)';
  try {
    const parsed = new URL(url);
    return parsed.hostname || url;
  } catch {
    return url;
  }
}

function normalizeChipColor(value) {
  const raw = String(value || '').trim();
  return /^#[0-9a-fA-F]{6}$/.test(raw) ? raw : '#3fb950';
}

function escapeHtml(value) {
  return String(value ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#039;');
}

export { loadCheckboxes, isCollapsed, resetCollapseState };
